# Releasing with Fragments

Assembling fragments turns them into a permanent upgrade script. After that the script is an ordinary
file in `sql/`, and the fragments are gone.

## Cutting a Release

1. Set the new version in `Cargo.toml`. A control file with
   `default_version = '@CARGO_VERSION@'` follows along.

2. Preview the plan:

   ```console
   $ cargo pgrx migrate info
   Extension: my_ext (0.25.0 -> 0.26.0)
   Output: /path/to/my_ext/sql/my_ext--0.25.0--0.26.0.sql
   Fragments: (3):
     - 101.add_custom_index.sql (id: 101)
     - 102.new_vector_proc.sql (id: 102)
     - 105.alter_vector_proc.sql (id: 105, depends on: [102])
   ```

3. Assemble:

   ```console
   $ cargo pgrx migrate assemble
     Assembling 3 SQL migration fragment(s) from sql/unreleased
      - 101.add_custom_index.sql
      - 102.new_vector_proc.sql
      - 105.alter_vector_proc.sql
          Saved assembled upgrade script to sql/my_ext--0.25.0--0.26.0.sql
        Removed consumed fragment 101.add_custom_index.sql
        Removed consumed fragment 102.new_vector_proc.sql
        Removed consumed fragment 105.alter_vector_proc.sql
   ```

4. Commit the new script and the deleted fragments together.

The target defaults to your extension's version when that's newer than every script in `sql/`, and
to the next patch otherwise. Pass a version to choose: `cargo pgrx migrate assemble 0.26.0`. The
previous version defaults to the newest non-pre-release script older than the target.

`assemble` checks everything it can before it changes anything, and refuses to:

- Replace a script that already exists. The first run deleted the fragments, so a second run would
  have nothing left to write. Delete the script yourself if you mean to rebuild it.
- Write an upgrade with no fragments, unless you pass `--allow-empty`.
- Guess a previous version it can't determine.
- Include a fragment that already shipped, which it recognizes in any script on the path to the
  previous version.
- Assemble a fragment whose `-- depends-on` target is in neither the unreleased directory nor a
  script on the path to the previous version.

`--dry-run` reports the same plan and the same errors without writing anything.

## Your First Release with Fragments

Assembly needs a previous version to name the script. If `sql/` has no upgrade scripts yet and
`Cargo.toml` already has the new version, there's nothing to read it from, so pass it:

```console
$ cargo pgrx migrate assemble --prev-version 0.1.0
```

Later releases find it in `sql/`.

## Extensions with a Literal `default_version`

If the control file names a version instead of `@CARGO_VERSION@`, pass `--update-control` to set it
to the target:

```console
$ cargo pgrx migrate assemble 0.26.0 --update-control
```

With `@CARGO_VERSION@` there's nothing to update, so the placeholder stays. `--update-control` then
checks that `Cargo.toml` already has the target version, and refuses if it doesn't.

## Release Candidates

Keep the fragments when you assemble a pre-release, because the final release needs them too:

```console
$ cargo pgrx migrate assemble 0.26.0-rc.1 --preserve-fragments
```

This writes `my_ext--0.25.0--0.26.0-rc.1.sql`. Assembling `0.26.0` later writes
`my_ext--0.25.0--0.26.0.sql` from the same fragments, because previous versions skip pre-releases.
Going through the release candidate would apply the same SQL twice.

There's no automatic path from `0.26.0-rc.1` to `0.26.0`. Testers on a release candidate need a
script you write by hand, or a fresh install.

While you test, `cargo pgrx install` notices fragments already in the newest script and doesn't
assemble them again, so they don't run twice on the update path. `cargo pgrx package` doesn't count
them as unreleased either.

## Patch Releases from a Stable Branch

To ship a fix from a `0.25.x` branch:

1. Merge the fix to your main branch with its fragment.
2. Cherry-pick the commit to `0.25.x`. The fragment arrives unchanged, and it has to stay
   byte-for-byte identical on both branches.
3. On `0.25.x`, set the patch version and run `cargo pgrx migrate assemble`, as for any release.
4. On the main branch, copy the new script into `sql/`. While `0.25.x` is still the latest
   release line, also delete the fragments it consumed from `sql/unreleased/` (`cargo pgrx migrate
   assemble` refuses to include them in the next release if you forget). Once a newer minor line
   such as `0.26.0` has already shipped, leave still-unreleased fragments on `main` alone and
   bridge `0.25.x` onto the newer line as shown below.

A fragment with a `depends-on` can only be backported once what it depends on is on that branch (in
`sql/` or the unreleased directory); `cargo pgrx migrate check --upstream origin/main` rejects
missing prerequisites as well as fragments that were edited or renamed during the cherry-pick,
including fragments that already shipped into an assembled script in `sql/` on `origin/main`. A
[mixed fragment](./fragments.md#keeping-released-and-unreleased-changes-apart) can't be backported
at all.

### Bridging a Patch Release onto a Newer Minor

If you release `0.25.7` after `0.26.0` is already out, `sql/` has `0.25.6 -> 0.25.7` and
`0.25.6 -> 0.26.0`, leaving users on `0.25.7` with no upgrade path to `0.26.x`. Once
`my_ext--0.25.6--0.25.7.sql` is in `sql/` alongside the `0.26.x` scripts, synthesize the bridge
script:

```console
$ cargo pgrx migrate bridge --from 0.25.7 --dry-run
Bridge: my_ext (0.25.7 -> 0.26.0, branched from 0.25.6)
Output: /path/to/my_ext/sql/my_ext--0.25.7--0.26.0.sql
Skipped (already applied): (1):
  - 102.fix_vector.sql
Included: (2):
  - 101.add_custom_index.sql
  - 105.alter_vector_proc.sql

$ cargo pgrx migrate bridge --from 0.25.7
    Bridging 0.25.7 -> 0.26.0 (branched from 0.25.6): 1 skipped, 2 included
       Saved bridge upgrade script to sql/my_ext--0.25.7--0.26.0.sql
```

`migrate bridge` finds the nearest ancestor branch point `B` of `--from` that already reaches the
newer upgrade line (`0.25.6` above), then:

- If `--from` introduced no SQL changes since `B`, copies the shortest path from `B` to the
  earliest release newer than `--from` (including copying a single hand-written script verbatim
  with an updated `\echo` header).
- Otherwise, walks forward along `B -> ... -> latest` to find the earliest release `T > --from`
  (or the explicit `--to <VERSION>`) whose cumulative `-- Fragment:` sections since `B` contain
  every fragment applied in `--from` with identical SQL, and writes only the remaining fragments.

`migrate bridge` refuses when a bridge cannot be synthesized safely, so you can write it by hand
instead:

- A fragment applied in `--from` has not shipped in any release up to the target, or its SQL
  differs from the newer line.
- An involved script has SQL outside `-- Fragment:` sections when fragment subtraction or
  multi-hop combination is required.
- Skipping an already-applied fragment would invert the order of two fragments that touch the same
  SQL object (commuting `CREATE SCHEMA IF NOT EXISTS` guards are allowed).
- `--from` already has a path to the latest release (unless `--to` is passed), or the output script
  already exists.

Object-overlap checks use the same top-level SQL lexer as [`migrate check`](./ci.md#what-it-cant-see),
so still verify synthesized bridge scripts with a real [`ALTER EXTENSION ... UPDATE` test](./testing.md).
Run `cargo pgrx migrate check --check-graph` in CI or during release prep to catch unbridged
maintenance releases before shipping.

## Releases with No Schema Changes

Postgres still needs a link in the chain. `--allow-empty` writes a script with nothing in it:

```console
$ cargo pgrx migrate assemble --allow-empty
```

## Packaging

`cargo pgrx package` refuses to build while unreleased fragments are waiting, so that they can't be
left out of a release by accident. It checks before compiling.

| Command | With unreleased fragments |
|---|---|
| `cargo pgrx package` | Fails |
| `cargo pgrx package --assemble-unreleased` | Includes them as a temporary upgrade, and sets `default_version` to the temporary version |
| `cargo pgrx package --no-assemble-unreleased` | Leaves them out |

If your main branch always has fragments waiting, use `--no-assemble-unreleased` for packages built
from it. RPM and DEB packages built from [`[package.metadata.rpm]` or
`[package.metadata.deb]`](../extension/package.md) hold the package's whole extension directory, so
the same flags apply to them. Avoid `--assemble-unreleased` there: it would ship a temporary version
in a distribution package. `cargo pgrx install --sudo` builds a package internally, and behaves like `install`: it
assembles fragments unless you pass `--no-assemble-unreleased`.

## Scripting a Release

`cargo pgrx migrate info --json` prints the plan without touching the disk:

```json
{
  "extension_name": "my_ext",
  "target_version": "0.26.0",
  "prev_version": "0.25.0",
  "output_file": "/path/to/my_ext/sql/my_ext--0.25.0--0.26.0.sql",
  "is_empty": false,
  "fragments": [
    { "filename": "101.add_custom_index.sql", "id": "101", "dependencies": [] }
  ]
}
```

`cargo pgrx migrate assemble --json` prints the same plan after doing the work. `cargo pgrx
migrate bridge --from <VERSION> --json` likewise prints its bridge plan (`from_version`,
`to_version`, `branch_point`, `output_file`, `is_empty`, `skipped_fragments`,
`included_fragments` and `copied_opaque`), and accepts `--sql-dir` and `--output-dir` so a release
job can inspect a combined directory of scripts and write the bridge elsewhere. Progress goes to
stderr for both commands, so stdout is always valid JSON. `--output-dir` writes the script
somewhere other than `sql/`, which suits a release job that doesn't commit to the branch.
