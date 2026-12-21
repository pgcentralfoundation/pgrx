//LICENSE Portions Copyright 2026-2026 PgCentral Foundation, Inc. <contact@pgcentral.org>
//LICENSE
//LICENSE All rights reserved.
//LICENSE
//LICENSE Use of this source code is governed by the MIT license that can be found in the LICENSE file.
//! Synthesize bridge upgrade scripts connecting a maintenance patch release (for example `0.27.2`,
//! cut from a `0.27.x` branch after `0.28.0` has already shipped) back onto a newer upgrade line.
//!
//! Postgres resolves `ALTER EXTENSION ... UPDATE` by taking the shortest path of exact
//! `<ext>--<old>--<new>.sql` filenames. Any patch cut on an older minor branch creates a dead-end
//! version node unless a bridge script `<ext>--<from>--<to>.sql` connects it onto the newer line.
//!
//! Bridge synthesis finds the nearest ancestor branch point `B` of `--from` that already reaches
//! the newer line, collects the `-- Fragment:` sections applied along `B -> ... -> from`, and:
//! - If `--from` introduced no SQL changes since `B`, copies `B -> T` for the earliest `T > from`
//!   (including verbatim copying of opaque hand-written scripts with an updated `\echo` header).
//! - Otherwise, walks `B -> ... -> latest` to find the earliest `T > from` (or explicit `--to`)
//!   whose cumulative fragments since `B` contain every fragment from `--from` with identical SQL,
//!   verifies via `sql::touched_objects()` that skipping already-applied fragments does not invert
//!   the order of overlapping DDL on the same object, and emits the remaining fragments.
//!
//! Because `sql::touched_objects()` only inspects top-level `CREATE`/`ALTER`/`DROP` statements
//! (ignoring dynamic SQL and `DO` blocks), bridge scripts should still be verified with a real
//! `ALTER EXTENSION ... UPDATE` test.
use super::MigrateContext;
use super::fragment::{
    ParsedScript, ShippedFragment, assemble_sections, parse_assembled_script, replace_echo_header,
};
use super::sql::{ObjectRef, touched_objects};
use super::version::{ExtVersion, MigrationGraph, UpgradeScript, existing_upgrade_scripts};
use crate::CommandExecute;
use eyre::{Context, eyre};
use owo_colors::OwoColorize;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Synthesize a bridge upgrade script connecting a maintenance release onto a newer line
#[derive(clap::Args, Debug)]
#[clap(author)]
pub(crate) struct Bridge {
    /// Version to bridge from (e.g. 0.27.2)
    #[clap(long, value_name = "VERSION")]
    pub(crate) from: String,

    /// Target version on the newer upgrade chain (defaults to the earliest release containing all fragments from `--from`)
    #[clap(long, value_name = "VERSION")]
    pub(crate) to: Option<String>,

    /// Directory of existing upgrade scripts to inspect (defaults to `<crate>/sql/`)
    #[clap(long, value_parser)]
    pub(crate) sql_dir: Option<PathBuf>,

    /// Output directory for the bridge script (defaults to `--sql-dir` or `<crate>/sql/`)
    #[clap(long, value_parser)]
    pub(crate) output_dir: Option<PathBuf>,

    /// Package to build (see `cargo help pkgid`)
    #[clap(long, short)]
    pub(crate) package: Option<String>,

    /// Path to Cargo.toml
    #[clap(long, value_parser)]
    pub(crate) manifest_path: Option<PathBuf>,

    /// Inspect the bridge plan without writing files
    #[clap(long)]
    pub(crate) dry_run: bool,

    /// Output bridge plan as JSON
    #[clap(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone)]
struct FromVersion(ExtVersion);

#[derive(Debug, Clone)]
struct ToVersion(ExtVersion);

#[derive(Debug, Clone, Copy)]
struct BridgeDirs<'a> {
    sql_dir: &'a Path,
    output_dir: &'a Path,
}

#[derive(Debug, Clone, Copy)]
struct FragmentObjects<'a> {
    fragment: &'a ShippedFragment,
    objects: &'a [ObjectRef],
}

#[derive(Debug, Serialize)]
struct BridgePlan {
    extension_name: String,
    from_version: ExtVersion,
    to_version: ExtVersion,
    branch_point: ExtVersion,
    output_file: PathBuf,
    is_empty: bool,
    skipped_fragments: Vec<String>,
    included_fragments: Vec<String>,
    copied_opaque: bool,
    #[serde(skip)]
    script: String,
}

fn read_parsed_script(script: &UpgradeScript) -> eyre::Result<ParsedScript> {
    let raw = fs::read_to_string(&script.path)
        .wrap_err_with(|| format!("failed to read `{}`", script.path.display()))?;
    Ok(parse_assembled_script(&raw))
}

fn check_object_overlap(
    earlier: FragmentObjects<'_>,
    later: FragmentObjects<'_>,
    reason: &str,
) -> eyre::Result<()> {
    for a in earlier.objects {
        for b in later.objects {
            if a.same_object(b) && !a.commutes_with(b) {
                return Err(eyre!(
                    "{reason}: `{}` and `{}` both touch `{a}`",
                    earlier.fragment.filename,
                    later.fragment.filename
                ));
            }
        }
    }
    Ok(())
}

enum SubtractResult {
    Missing(Vec<String>),
    Ready { kept: Vec<ShippedFragment>, skipped: Vec<String> },
}

fn subtract_fragments(
    from: &FromVersion,
    target: &ToVersion,
    branch_fragments: &[ShippedFragment],
    target_fragments: &[ShippedFragment],
) -> eyre::Result<SubtractResult> {
    let from = &from.0;
    let target = &target.0;
    let mut target_by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (idx, fragment) in target_fragments.iter().enumerate() {
        target_by_name.entry(fragment.filename.as_str()).or_default().push(idx);
    }

    let mut missing = Vec::new();
    let mut matched_target_indices: Vec<usize> = Vec::new();
    let mut used_indices = BTreeSet::new();

    for branch_frag in branch_fragments {
        let Some(candidates) = target_by_name.get(branch_frag.filename.as_str()) else {
            missing.push(branch_frag.filename.clone());
            continue;
        };
        let Some(&target_idx) = candidates.iter().find(|&&idx| !used_indices.contains(&idx)) else {
            missing.push(branch_frag.filename.clone());
            continue;
        };
        let target_frag = &target_fragments[target_idx];
        if branch_frag.sql_content.trim() != target_frag.sql_content.trim() {
            return Err(eyre!(
                "cannot bridge `{from}` to `{target}`: fragment `{}` differs between `{from}` and `{target}`",
                branch_frag.filename
            ));
        }
        used_indices.insert(target_idx);
        matched_target_indices.push(target_idx);
    }

    if !missing.is_empty() {
        return Ok(SubtractResult::Missing(missing));
    }

    let target_objects: Vec<Vec<ObjectRef>> =
        target_fragments.iter().map(|f| touched_objects(&f.sql_content)).collect();

    // Check relative-order inversions among already-applied fragments: if `a` ran before `b` on the
    // branch, but `b` ran before `a` on the mainline, overlapping objects would end up in a
    // different state.
    for pos_a in 0..matched_target_indices.len() {
        let target_idx_a = matched_target_indices[pos_a];
        for &target_idx_b in &matched_target_indices[(pos_a + 1)..] {
            if target_idx_a > target_idx_b {
                check_object_overlap(
                    FragmentObjects {
                        fragment: &target_fragments[target_idx_b],
                        objects: &target_objects[target_idx_b],
                    },
                    FragmentObjects {
                        fragment: &target_fragments[target_idx_a],
                        objects: &target_objects[target_idx_a],
                    },
                    &format!(
                        "cannot safely bridge `{from}` to `{target}`: already-applied fragments ran in opposite order on `{from}` vs `{target}`"
                    ),
                )?;
            }
        }
    }

    // Check inversions between kept and skipped fragments: any kept fragment that originally ran
    // before a skipped fragment will now run *after* it during `from -> target`.
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    for (idx, fragment) in target_fragments.iter().enumerate() {
        if used_indices.contains(&idx) {
            skipped.push(fragment.filename.clone());
            continue;
        }
        for &skipped_idx in used_indices.range((idx + 1)..) {
            check_object_overlap(
                FragmentObjects { fragment, objects: &target_objects[idx] },
                FragmentObjects {
                    fragment: &target_fragments[skipped_idx],
                    objects: &target_objects[skipped_idx],
                },
                &format!(
                    "cannot safely bridge `{from}` to `{target}`: kept fragment runs before already-applied fragment on the mainline path"
                ),
            )?;
        }
        kept.push(fragment.clone());
    }

    Ok(SubtractResult::Ready { kept, skipped })
}

fn build_bridge_plan(
    extname: &str,
    dirs: BridgeDirs<'_>,
    from: FromVersion,
    explicit_to: Option<ToVersion>,
) -> eyre::Result<BridgePlan> {
    let BridgeDirs { sql_dir, output_dir } = dirs;
    let from = from.0;
    if from.is_prerelease() {
        eyre::bail!("cannot bridge from prerelease version `{from}`");
    }

    let explicit_to = match explicit_to {
        Some(ToVersion(to)) => {
            if to.is_prerelease() {
                eyre::bail!("cannot bridge to prerelease version `{to}`");
            }
            if to <= from {
                eyre::bail!("bridge target `{to}` must be newer than `--from` version `{from}`");
            }
            Some(to)
        }
        None => None,
    };

    let scripts = existing_upgrade_scripts(sql_dir, extname)?;
    let graph = MigrationGraph::from_scripts(&scripts);
    let latest = graph
        .latest_target()
        .ok_or_else(|| eyre!("no released upgrade scripts found in `{}`", sql_dir.display()))?;

    if !graph.contains_version(&from) {
        eyre::bail!("version `{from}` was not found in `{}`", sql_dir.display());
    }

    if latest <= &from {
        eyre::bail!(
            "cannot bridge `{from}`: no newer released version exists in `{}` (latest is `{latest}`)",
            sql_dir.display()
        );
    }

    if explicit_to.is_none()
        && let Some(existing_path) = graph.shortest_path(&from, latest)
    {
        let hops = std::iter::once(from.to_string())
            .chain(existing_path.iter().map(|s| s.target.to_string()))
            .collect::<Vec<_>>()
            .join(" -> ");
        eyre::bail!(
            "`{from}` already has an upgrade path to `{latest}` ({hops}). Pass `--to <VERSION>` to create an explicit bridge."
        );
    }

    let mainline_target = explicit_to.as_ref().unwrap_or(latest);
    let mainline_nodes = graph.reachable_to(mainline_target);
    if mainline_nodes.is_empty() {
        eyre::bail!("target version `{mainline_target}` was not found in `{}`", sql_dir.display());
    }

    let (branch_point, branch_edges) = graph
        .nearest_ancestor_in(&from, &mainline_nodes)
        .ok_or_else(|| {
            eyre!(
                "could not find a branch-point ancestor of `{from}` that reaches `{mainline_target}` in `{}`",
                sql_dir.display()
            )
        })?;

    let mut branch_fragments = Vec::new();
    for edge in &branch_edges {
        match read_parsed_script(edge)? {
            ParsedScript::Empty => {}
            ParsedScript::Fragments(frags) => branch_fragments.extend(frags),
            ParsedScript::Opaque { .. } => {
                eyre::bail!(
                    "cannot synthesize a bridge from `{from}`: `{}` contains SQL outside `-- Fragment:` sections",
                    edge.path.display()
                );
            }
        }
    }

    let mainline_edges = graph.shortest_path(branch_point, mainline_target).ok_or_else(|| {
        eyre!("internal error: branch point `{branch_point}` did not reach `{mainline_target}`")
    })?;

    // Collect candidate prefixes of `mainline_edges` whose target is `> from`.
    let candidate_prefixes: Vec<usize> = match explicit_to {
        Some(_) => vec![mainline_edges.len()],
        None => mainline_edges
            .iter()
            .enumerate()
            .filter_map(|(idx, edge)| (edge.target > from).then_some(idx + 1))
            .collect(),
    };
    if candidate_prefixes.is_empty() {
        eyre::bail!(
            "no version newer than `{from}` was found along `{branch_point} -> {mainline_target}`"
        );
    }

    // Fast path: when `--from` introduced no SQL changes since `branch_point`, its schema matches
    // `branch_point`, so copying the shortest prefix to the first version `> from` is exact (even
    // if that edge is an opaque/hand-written script).
    if branch_fragments.is_empty() {
        let prefix_len = candidate_prefixes[0];
        let prefix = &mainline_edges[..prefix_len];
        let to_version = prefix.last().unwrap().target.clone();
        let output_file = output_dir.join(format!("{extname}--{from}--{to_version}.sql"));

        let mut parsed_prefix = Vec::with_capacity(prefix.len());
        for edge in prefix {
            parsed_prefix.push((edge, read_parsed_script(edge)?));
        }

        if parsed_prefix.len() == 1
            && let ParsedScript::Opaque { raw_sql } = &parsed_prefix[0].1
        {
            let script = replace_echo_header(extname, &to_version.to_string(), raw_sql);
            return Ok(BridgePlan {
                extension_name: extname.to_string(),
                from_version: from,
                to_version,
                branch_point: branch_point.clone(),
                output_file,
                is_empty: false,
                skipped_fragments: Vec::new(),
                included_fragments: Vec::new(),
                copied_opaque: true,
                script,
            });
        }

        let mut included = Vec::new();
        for (edge, parsed) in parsed_prefix {
            match parsed {
                ParsedScript::Empty => {}
                ParsedScript::Fragments(frags) => included.extend(frags),
                ParsedScript::Opaque { .. } => {
                    eyre::bail!(
                        "cannot combine opaque script `{}` across multiple hops when bridging `{from}` to `{to_version}`",
                        edge.path.display()
                    );
                }
            }
        }
        let script = assemble_sections(
            extname,
            &to_version.to_string(),
            included.iter().map(|f| (f.filename.as_str(), f.sql_content.as_str())),
        );
        return Ok(BridgePlan {
            extension_name: extname.to_string(),
            from_version: from,
            to_version,
            branch_point: branch_point.clone(),
            output_file,
            is_empty: included.is_empty(),
            skipped_fragments: Vec::new(),
            included_fragments: included.into_iter().map(|f| f.filename).collect(),
            copied_opaque: false,
            script,
        });
    }

    // Fragment-subtraction path: find the earliest candidate target whose cumulative fragments
    // since `branch_point` contain all fragments applied along `branch_point -> from`.
    let mut last_missing: Vec<String> = Vec::new();
    let mut cumulative_fragments = Vec::new();
    let mut loaded_edges = 0usize;

    for prefix_len in candidate_prefixes {
        for edge in &mainline_edges[loaded_edges..prefix_len] {
            match read_parsed_script(edge)? {
                ParsedScript::Empty => {}
                ParsedScript::Fragments(frags) => cumulative_fragments.extend(frags),
                ParsedScript::Opaque { .. } => {
                    eyre::bail!(
                        "cannot subtract fragments across opaque script `{}` while bridging `{from}`",
                        edge.path.display()
                    );
                }
            }
        }
        loaded_edges = prefix_len;

        let candidate_target = &mainline_edges[prefix_len - 1].target;
        match subtract_fragments(
            &FromVersion(from.clone()),
            &ToVersion(candidate_target.clone()),
            &branch_fragments,
            &cumulative_fragments,
        )? {
            SubtractResult::Missing(missing) => {
                last_missing = missing;
            }
            SubtractResult::Ready { kept, skipped } => {
                let to_version = candidate_target.clone();
                let output_file = output_dir.join(format!("{extname}--{from}--{to_version}.sql"));
                let script = assemble_sections(
                    extname,
                    &to_version.to_string(),
                    kept.iter().map(|f| (f.filename.as_str(), f.sql_content.as_str())),
                );
                return Ok(BridgePlan {
                    extension_name: extname.to_string(),
                    from_version: from,
                    to_version,
                    branch_point: branch_point.clone(),
                    output_file,
                    is_empty: kept.is_empty(),
                    skipped_fragments: skipped,
                    included_fragments: kept.into_iter().map(|f| f.filename).collect(),
                    copied_opaque: false,
                    script,
                });
            }
        }
    }

    Err(eyre!(
        "cannot bridge `{from}` onto `{mainline_target}`: fragment(s) applied in `{from}` are not present in any release up to `{mainline_target}`: {}",
        last_missing.join(", ")
    ))
}

fn already_exists(path: &Path) -> eyre::Report {
    eyre!(
        "`{}` already exists, and bridging would replace it. Delete it first if you mean to rebuild it.",
        path.display()
    )
}

fn write_bridge_script(plan: &BridgePlan) -> eyre::Result<()> {
    let path = &plan.output_file;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .wrap_err_with(|| format!("failed to create output directory `{}`", dir.display()))?;
    }
    let mut file = fs::File::create_new(path).map_err(|err| match err.kind() {
        ErrorKind::AlreadyExists => already_exists(path),
        _ => eyre!(err).wrap_err(format!("failed to create `{}`", path.display())),
    })?;
    file.write_all(plan.script.as_bytes())
        .wrap_err_with(|| format!("failed to write `{}`", path.display()))
}

fn render_bridge_plan_text(plan: &BridgePlan) {
    println!(
        "{} {} ({} -> {}, branched from {})",
        "Bridge:".bold(),
        plan.extension_name.cyan(),
        plan.from_version.yellow(),
        plan.to_version.green(),
        plan.branch_point
    );
    println!("{} {}", "Output:".bold(), plan.output_file.display());
    if !plan.skipped_fragments.is_empty() {
        println!("{} ({}):", "Skipped (already applied):".bold(), plan.skipped_fragments.len());
        for name in &plan.skipped_fragments {
            println!("  - {}", name.yellow());
        }
    }
    if plan.copied_opaque {
        println!("{} copied verbatim from opaque script", "Contents:".bold());
    } else if plan.is_empty {
        println!("{} none (stub upgrade script)", "Included:".bold());
    } else {
        println!("{} ({}):", "Included:".bold(), plan.included_fragments.len());
        for name in &plan.included_fragments {
            println!("  - {}", name.cyan());
        }
    }
}

impl CommandExecute for Bridge {
    #[tracing::instrument(level = "error", skip(self))]
    fn execute(self) -> eyre::Result<()> {
        let context = MigrateContext::load(self.package.as_deref(), self.manifest_path.as_deref())?;
        let from = FromVersion(ExtVersion::from_arg(&self.from)?);
        let to = self.to.as_deref().map(ExtVersion::from_arg).transpose()?.map(ToVersion);

        let sql_dir = self.sql_dir.as_deref().unwrap_or(&context.sql_dir);
        let output_dir = self.output_dir.as_deref().unwrap_or(sql_dir);

        let plan =
            build_bridge_plan(&context.extname, BridgeDirs { sql_dir, output_dir }, from, to)?;
        if plan.output_file.exists() {
            return Err(already_exists(&plan.output_file));
        }

        if !self.dry_run {
            if plan.copied_opaque {
                eprintln!(
                    "{} {} -> {} (branched from {}): copied opaque script",
                    "    Bridging".bold().green(),
                    plan.from_version.yellow(),
                    plan.to_version.green(),
                    plan.branch_point,
                );
            } else {
                eprintln!(
                    "{} {} -> {} (branched from {}): {} skipped, {} included",
                    "    Bridging".bold().green(),
                    plan.from_version.yellow(),
                    plan.to_version.green(),
                    plan.branch_point,
                    plan.skipped_fragments.len(),
                    plan.included_fragments.len(),
                );
            }
            write_bridge_script(&plan)?;
            eprintln!(
                "{} bridge upgrade script to {}",
                "       Saved".bold().green(),
                plan.output_file.display().cyan()
            );
        }

        if self.json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else if self.dry_run {
            render_bridge_plan_text(&plan);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::migrate::fragment::assemble_sections;

    fn ver(s: &str) -> ExtVersion {
        ExtVersion::parse(s).unwrap()
    }

    fn write_assembled(dir: &Path, prev: &str, target: &str, frags: &[(&str, &str)]) {
        let sql = assemble_sections("my_ext", target, frags.iter().copied());
        fs::write(dir.join(format!("my_ext--{prev}--{target}.sql")), sql).unwrap();
    }

    fn test_plan(dir: &Path, from: &str, to: Option<&str>) -> eyre::Result<BridgePlan> {
        build_bridge_plan(
            "my_ext",
            BridgeDirs { sql_dir: dir, output_dir: dir },
            FromVersion(ver(from)),
            to.map(|v| ToVersion(ver(v))),
        )
    }

    #[test]
    fn bridge_plan_matrix() {
        let frag_a = ("7175.prox_not.sql", "CREATE FUNCTION prox_not() RETURNS int;");
        let frag_b =
            ("7648.pdb_vector.sql", "CREATE SCHEMA IF NOT EXISTS pdb;\nCREATE TYPE pdb.vector;");
        let frag_c = ("7672.drop_term_set.sql", "DROP AGGREGATE IF EXISTS pdb.term_set(bigint);");
        let frag_d = (
            "7855.login.sql",
            "CREATE SCHEMA IF NOT EXISTS pdb;\nCREATE FUNCTION login_banner() RETURNS void;",
        );
        let frag_e = ("7862.mlt.sql", "CREATE OR REPLACE FUNCTION mlt() RETURNS text;");

        // 1. Partial backport of 0.28.0 into 0.27.2 (exact ParadeDB 0.27.2 -> 0.28.0 case).
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(dir.path(), "0.27.0", "0.27.1", &[]);
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[frag_b]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_a, frag_b, frag_c]);
            write_assembled(dir.path(), "0.28.0", "0.28.1", &[frag_d, frag_e]);

            let plan = test_plan(dir.path(), "0.27.2", None).unwrap();
            assert_eq!(plan.branch_point, ver("0.27.1"));
            assert_eq!(plan.to_version, ver("0.28.0"));
            assert_eq!(plan.skipped_fragments, vec!["7648.pdb_vector.sql"]);
            assert_eq!(
                plan.included_fragments,
                vec!["7175.prox_not.sql", "7672.drop_term_set.sql"]
            );
            assert!(plan.script.contains("UPDATE TO '0.28.0'"));
            assert!(plan.script.contains("CREATE FUNCTION prox_not"));
            assert!(!plan.script.contains("CREATE TYPE pdb.vector"));
        }

        // 2. Pure-Rust empty maintenance patch 0.27.3 atop already-bridged 0.27.2.
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[frag_b]);
            write_assembled(dir.path(), "0.27.2", "0.27.3", &[]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_a, frag_b, frag_c]);
            write_assembled(dir.path(), "0.27.2", "0.28.0", &[frag_a, frag_c]);
            write_assembled(dir.path(), "0.28.0", "0.28.1", &[frag_d, frag_e]);

            let plan = test_plan(dir.path(), "0.27.3", None).unwrap();
            assert_eq!(plan.branch_point, ver("0.27.2"));
            assert_eq!(plan.to_version, ver("0.28.0"));
            assert!(plan.skipped_fragments.is_empty());
            assert_eq!(
                plan.included_fragments,
                vec!["7175.prox_not.sql", "7672.drop_term_set.sql"]
            );
        }

        // 3. Maintenance patch 0.27.3 backports a 0.28.1 fragment (not in 0.28.0), including
        // commuting `CREATE SCHEMA IF NOT EXISTS pdb;` across kept and skipped fragments.
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[frag_b]);
            write_assembled(dir.path(), "0.27.2", "0.27.3", &[frag_d]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_a, frag_b, frag_c]);
            write_assembled(dir.path(), "0.27.2", "0.28.0", &[frag_a, frag_c]);
            write_assembled(dir.path(), "0.28.0", "0.28.1", &[frag_d, frag_e]);

            let plan = test_plan(dir.path(), "0.27.3", None).unwrap();
            assert_eq!(plan.branch_point, ver("0.27.2"));
            assert_eq!(plan.to_version, ver("0.28.1"));
            assert_eq!(plan.skipped_fragments, vec!["7855.login.sql"]);
            assert_eq!(
                plan.included_fragments,
                vec!["7175.prox_not.sql", "7672.drop_term_set.sql", "7862.mlt.sql"]
            );
        }

        // 4. Empty patch copying across an opaque hand-written script succeeds cleanly.
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[]);
            fs::write(
                dir.path().join("my_ext--0.27.1--0.28.0.sql"),
                "\\echo Use \"ALTER EXTENSION my_ext UPDATE TO '0.28.0'\" to load this file. \\quit\nDO $$ BEGIN PERFORM 1; END $$;\n",
            )
            .unwrap();

            let plan = test_plan(dir.path(), "0.27.2", None).unwrap();
            assert!(plan.copied_opaque);
            assert_eq!(plan.to_version, ver("0.28.0"));
            assert!(plan.script.contains("DO $$ BEGIN PERFORM 1; END $$;"));
        }

        // 5. Out-of-order SQL fragment not yet in any 0.28.x release fails clearly.
        {
            let dir = tempfile::tempdir().unwrap();
            let unreleased = ("9000.hotfix.sql", "CREATE FUNCTION hotfix() RETURNS void;");
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[unreleased]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_a]);

            let err = test_plan(dir.path(), "0.27.2", None).unwrap_err();
            assert!(err.to_string().contains("9000.hotfix.sql"), "{err}");
        }

        // 6. Diverged fragment bytes between branch and mainline fail clearly.
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(
                dir.path(),
                "0.27.1",
                "0.27.2",
                &[("7648.pdb_vector.sql", "CREATE TYPE pdb.vector_v1;")],
            );
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_b]);

            let err = test_plan(dir.path(), "0.27.2", None).unwrap_err();
            assert!(err.to_string().contains("differs between"), "{err}");
        }

        // 7. Ordering inversion on the same released object is rejected via `touched_objects()`.
        {
            let dir = tempfile::tempdir().unwrap();
            let v2 = ("7100.f_v2.sql", "CREATE OR REPLACE FUNCTION shared_fn() RETURNS int;");
            let v3 = ("7900.f_v3.sql", "CREATE OR REPLACE FUNCTION shared_fn() RETURNS int;");
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[v3]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[v2]);
            write_assembled(dir.path(), "0.28.0", "0.28.1", &[v3]);

            let err = test_plan(dir.path(), "0.27.2", None).unwrap_err();
            assert!(err.to_string().contains("FUNCTION shared_fn()"), "{err}");
            assert!(err.to_string().contains("7100.f_v2.sql"), "{err}");
            assert!(err.to_string().contains("7900.f_v3.sql"), "{err}");
        }

        // 8. Already-connected version is refused unless `--to` is explicitly supplied.
        {
            let dir = tempfile::tempdir().unwrap();
            write_assembled(dir.path(), "0.27.1", "0.27.2", &[frag_b]);
            write_assembled(dir.path(), "0.27.1", "0.28.0", &[frag_a, frag_b]);
            write_assembled(dir.path(), "0.27.2", "0.28.0", &[frag_a]);

            let err = test_plan(dir.path(), "0.27.2", None).unwrap_err();
            assert!(err.to_string().contains("already has an upgrade path"), "{err}");
        }
    }
}
