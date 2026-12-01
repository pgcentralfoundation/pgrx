//LICENSE Portions Copyright 2026 PgCentral Foundation, Inc. <contact@pgcentral.org>
//LICENSE
//LICENSE Use of this source code is governed by the MIT license that can be found in the LICENSE file.

//! Establish the selected C compilation environment before macro analysis.

//! Discovery reconciles the Clang executable with the loaded libclang, including active
//! macros, included files, target facts, and declaration identities. Bounded compiler probes
//! establish facts that a declaration-only AST cannot supply, such as bitfield promotions and
//! inline definitions. Input fingerprints and recorded searches make later generation reject
//! a changed environment rather than silently mixing compiler observations.

use crate::{
    ActiveMacro, ActiveProvenance, BuildInputs, ByteOrder, CompilationProfile, CompilerIdentity,
    DeclarationCatalog, Error, FloatingKind, FloatingPointFacts, FloatingType, FrontendOutput,
    IntegerConstant, IntegerKind, IntegerType, IntegerValue, MacroDefinition, MacroDependencyGraph,
    MacroEnvironment, MacroInventory, MacroKind, MacroScanner, MicrosoftIntegerTypes,
    MicrosoftIntegerWidth, SignedOverflow, TargetFacts, TokenKind, TypeCategory, TypeInfo,
};
use clang::{EntityKind, EntityVisitResult, TranslationUnit, Type, TypeKind};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Decode historical flags without losing Windows paths or inventing missing compiler options.
mod arguments;
/// Probe implementation-specific field promotions and access units before admitting native bitfield
/// capabilities.
mod bitfields;
pub use arguments::split_recorded_cflags;
/// Prove supported compiler operations by prototype and bounded LLVM effect witnesses.
mod builtins;
/// Give assert-enabled and release PostgreSQL one set of generated macros.
mod flavors;
pub(crate) use flavors::ASSERTION_REPORT;
pub use flavors::Flavors;
pub(crate) use flavors::Inert;
/// Reparse original inline bodies to prove local definitions match the declaration-only catalog.
mod definitions;
/// Recheck complete input bytes with a host-appropriate SHA-256 backend and per-pass alias sharing.
mod fingerprints;
pub use fingerprints::sha256_hex;
pub(crate) use fingerprints::{file_identities, fingerprint_files};
/// Copy canonical C shape graphs while translation-unit handles remain live, preserving nominal
/// identity and layout.
mod types;
/// Prove source integer constant expressions are zero so null-pointer identity is never inferred from
/// runtime values.
pub(crate) mod zero_constants;

/// Bound compiler pipes and the owned inclusion witness so output cannot exhaust memory or disk.
const OUTPUT_LIMIT: u64 = 16 * 1024 * 1024;
/// Compiler flags that consume a separate value and must be parsed without confusing it with another
/// input.
pub(crate) const VALUE_OPTIONS: &[&str] = &[
    "-I",
    "-isystem",
    "-cxx-isystem",
    "-iquote",
    "-idirafter",
    "-F",
    "-iframework",
    "-isysroot",
    "--sysroot",
    "-resource-dir",
    "-target",
    "--target",
    "-arch",
    "-D",
    "-U",
    "-include",
    "-imacros",
    "-std",
    "-B",
    "-ccc-gcc-name",
    "--gcc-triple",
    "--gcc-toolchain",
    "-gcc-toolchain",
    "--gcc-install-dir",
];

/// Query original C type-operator alignment separately from each type's native storage layout.
pub(crate) const ALIGNMENT_PROBES: &[(&str, &str)] = &[
    ("CBool", "_Bool"),
    ("CChar", "char"),
    ("CSignedChar", "signed char"),
    ("CUnsignedChar", "unsigned char"),
    ("CShort", "short"),
    ("CUnsignedShort", "unsigned short"),
    ("CInt", "int"),
    ("CUnsignedInt", "unsigned int"),
    ("CLong", "long"),
    ("CUnsignedLong", "unsigned long"),
    ("CLongLong", "long long"),
    ("CUnsignedLongLong", "unsigned long long"),
    ("CInt128", "__int128"),
    ("CUnsignedInt128", "unsigned __int128"),
    ("CFloat32", "float"),
    ("CFloat64", "double"),
    ("CPointer", "void *"),
    ("CFunctionPointer", "__pgrx_c_function_pointer"),
];

/// Failure to establish an agreed compiler environment or obtain its declarations.
#[derive(Debug, thiserror::Error)]
pub enum FrontendError {
    /// The underlying scanner could not produce a complete reliable inventory.
    #[error(transparent)]
    Discovery(
        /// Original scanner failure preserved through the frontend/CLI boundary.
        #[from]
        Error,
    ),
    /// Compiler arguments could change or bypass the coherent inspected C phase.
    #[error("invalid Clang analysis arguments: {0}")]
    Arguments(
        /// The unsupported option or argument detail that prevented a reproducible compiler phase.
        String,
    ),
    /// The selected tool could not be executed or its owned streams could not be read.
    #[error("could not run {}: {source}", compiler.display())]
    CompilerIo {
        /// The selected executable whose invocation failed or whose target facts are being recorded.
        compiler: PathBuf,
        /// The underlying I/O or parsing failure retained for actionable diagnostics.
        source: io::Error,
    },
    /// An input, probe or witness file could not be created, read, written or resolved.
    #[error("could not access {}: {source}", path.display())]
    FileIo {
        /// The file or directory at which the filesystem operation failed.
        path: PathBuf,
        /// The underlying filesystem failure retained for actionable diagnostics.
        source: io::Error,
    },
    /// Generated native source or staged artifacts could not be accessed reliably.
    #[error("native support I/O at {}: {source}", path.display())]
    NativeIo {
        /// Native source or output path at which the filesystem operation failed.
        path: PathBuf,
        /// The underlying I/O or parsing failure retained for actionable diagnostics.
        source: io::Error,
    },
    /// A tool phase exited unsuccessfully, with status and diagnostics retained.
    #[error("{} failed ({status}): {diagnostics}", compiler.display())]
    CompilerFailed {
        /// The selected executable whose invocation failed or whose target facts are being recorded.
        compiler: PathBuf,
        /// Unsuccessful driver or archiver exit status retained alongside diagnostics.
        status: ExitStatus,
        /// Owned compiler diagnostics associated with this discovery or tool phase.
        diagnostics: String,
    },
    /// A signal ended a tool phase before it exited, for example an out-of-memory kill on a
    /// loaded machine. Unlike [`FrontendError::CompilerFailed`], it says nothing about the
    /// input, so no caller treats it as a rejected probe.
    #[error("{} was terminated ({status}): {diagnostics}", compiler.display())]
    CompilerTerminated {
        /// The executable that was terminated.
        compiler: PathBuf,
        /// The status that records the terminating signal.
        status: ExitStatus,
        /// Diagnostics the tool wrote before it was terminated.
        diagnostics: String,
    },
    /// A compiler output pipe exceeded the bounded capture budget.
    #[error("{} exceeded the {OUTPUT_LIMIT}-byte output limit", .0.display())]
    OutputLimit(
        /// The tool executable whose captured output exceeded its byte budget.
        PathBuf,
    ),
    /// No acceptable executable could be selected for the loaded libclang release.
    #[error("could not find a compatible Clang executable: {0}")]
    CompilerUnavailable(
        /// The missing or incompatible compiler selection detail.
        String,
    ),
    /// Compiler paths, inputs, or effective semantics disagreed with the recorded inspection.
    #[error("incompatible compiler environment: {0}")]
    Environment(
        /// The disagreement or changed-input detail that invalidates compiler fact coherence.
        String,
    ),
    /// Required compiler output was malformed, incomplete, or outside the bounded proof grammar.
    #[error("invalid Clang output: {0}")]
    Output(
        /// The malformed or incomplete compiler output detail.
        String,
    ),
    /// Inspection failed after compiler lookup. A caller that caches the failure must track
    /// `inputs`: installing, replacing or reordering compilers can change the outcome.
    #[error("{error}")]
    WithInputs {
        /// The failure itself.
        error: Box<FrontendError>,
        /// The lookup's candidates, directories and environment, or the complete profile inputs
        /// once inspection has recorded them.
        inputs: Box<BuildInputs>,
    },
}

/// Owned driver output from one bounded invocation; later phases interpret stdout facts and stderr
/// diagnostics separately.
pub(crate) struct CompilerOutput {
    /// Successful driver output consumed as preprocessing, dependency, or LLVM facts.
    pub(crate) stdout: String,
    /// Diagnostics and verbose driver configuration captured separately from phase fact output.
    pub(crate) stderr: String,
}

/// Inspect original headers under one verified compiler and libclang environment.
///
/// Clang's final macro dump supplies active definitions. Libclang supplies physical
/// origins and compiler/command-line context. Repeated observations of the same
/// origin are deduplicated; distinct matching physical definitions remain ambiguous.
///
/// Once compiler lookup examines a candidate, a failure is [`FrontendError::WithInputs`] unless
/// the lookup's own inputs cannot be recorded: a recorded compiler environment variable such as
/// `CPATH` is not UTF-8, the working directory cannot be determined, or a lookup candidate cannot
/// be examined or changes while it is fingerprinted. That recording failure carries no inputs.
pub fn inspect(
    scanner: &MacroScanner,
    header: &Path,
    arguments: &[String],
    preferred_compiler: Option<&Path>,
) -> Result<FrontendOutput, FrontendError> {
    inspect_with_compiler_hint(scanner, header, arguments, preferred_compiler, None)
}

/// Resolve driver preference, reconcile driver/libclang observations, and probe facts before exposing
/// a frontend snapshot.
pub(crate) fn inspect_with_compiler_hint(
    scanner: &MacroScanner,
    header: &Path,
    arguments: &[String],
    preferred_compiler: Option<&Path>,
    configured_compiler: Option<&Path>,
) -> Result<FrontendOutput, FrontendError> {
    let arguments = prepare_arguments(arguments)?;
    validate_arguments(&arguments)?;
    let requested_header = input_path(header)?;
    let libclang_version = clang::get_version();
    let CompilerSelection { executable, search } =
        find_compiler(preferred_compiler, configured_compiler, &libclang_version)?;
    // From here on a failure carries what it examined, so a caller that caches
    // the failure can retry it after the changes that would invalidate a
    // successful profile: the lookup until the profile's inputs are recorded,
    // then those inputs. A failure to record the lookup itself has nothing to
    // carry and is returned alone.
    let mut frontend = inspect_selected(
        scanner,
        requested_header,
        arguments,
        executable,
        libclang_version,
        &search,
    )
    .map_err(|error| search.track(error))?;
    if let Err(error) = prove_snapshot_facts(scanner, &mut frontend) {
        let inputs = Box::new(frontend.profile.inputs);
        return Err(FrontendError::WithInputs { error: Box::new(error), inputs });
    }
    Ok(frontend)
}

/// Reconcile driver and libclang observations under the selected driver and record the inputs
/// of the resulting profile.
fn inspect_selected(
    scanner: &MacroScanner,
    requested_header: PathBuf,
    arguments: Vec<String>,
    compiler: PathBuf,
    libclang_version: String,
    search: &CompilerSearch,
) -> Result<FrontendOutput, FrontendError> {
    // The supplied spelling determines quoted-include lookup, including through
    // symlink wrappers. Canonical paths are only identities for comparison/tracking.
    let header = requested_header.clone();
    let version = compatible_version(&compiler, &libclang_version)?;
    let mut arguments = arguments;
    if !arguments.iter().any(|arg| arg == "-resource-dir" || arg.starts_with("-resource-dir=")) {
        let resource = run_compiler(&compiler, &["-print-resource-dir".into()])?;
        let resource = input_path(Path::new(resource.stdout.trim()))?;
        arguments.push(format!("-resource-dir={}", path_string(&resource)?));
    }
    let witness = tempfile::Builder::new()
        .prefix("pgrx-c-macros-includes-")
        .tempfile()
        .map_err(|source| FrontendError::FileIo { path: std::env::temp_dir(), source })?;
    // Unlike -H, this compiler callback includes headers processed in the
    // predefines stage, including -include and -imacros roots. Its output goes
    // to an owned file so diagnostics cannot be mistaken for physical paths.
    let options = [
        "-E",
        "-dM",
        "-v",
        "-Xclang",
        "-header-include-file",
        "-Xclang",
        path_string(witness.path())?,
        "-Xclang",
        "-sys-header-deps",
    ];
    let preprocessing = run_compiler_with_input(
        &compiler,
        &driver_arguments(&arguments, &options, Some(&header)),
        None,
        Some(witness.path()),
    )?;
    let mut witnessed = Vec::new();
    std::fs::File::open(witness.path())
        .and_then(|file| file.take(OUTPUT_LIMIT + 1).read_to_end(&mut witnessed))
        .map_err(|source| FrontendError::FileIo { path: witness.path().into(), source })?;
    if witnessed.len() as u64 > OUTPUT_LIMIT {
        return Err(FrontendError::OutputLimit(compiler));
    }
    let witnessed = String::from_utf8(witnessed)
        .map_err(|error| FrontendError::Output(format!("non-UTF-8 header witness: {error}")))?;
    validate_driver_configuration(&preprocessing.stderr)?;
    let live = tokenize_snapshot(scanner, &preprocessing.stdout, &arguments)?;
    let dependencies = preprocess(&compiler, &header, &arguments, &["-M", "-MT", "pgrx_c_macros"])?;
    let driver_files = parse_dependencies(&dependencies.stdout)?;
    let directory = std::env::current_dir().map_err(|error| {
        FrontendError::Environment(format!("could not resolve the working directory: {error}"))
    })?;
    let (inventory, declarations, target, included, skipped) =
        scanner.with_translation_unit(&header, &arguments, None, |unit, inventory| {
            let (declarations, included) = collect_declarations(unit);
            let skipped = flavors::skipped(unit, &directory);
            Ok((inventory, declarations, unit.get_target(), included, skipped))
        })?;
    let triple = compiler_triple(&preprocessing.stderr)?;
    if triple != target.triple {
        return Err(FrontendError::Environment(format!(
            "compiler target {} differs from libclang target {}",
            triple, target.triple
        )));
    }
    let library_files = included
        .into_iter()
        .chain(std::iter::once(header.clone()))
        .map(|path| absolute_path(&path))
        .collect::<Result<BTreeSet<_>, _>>()?;
    // Dependency output also includes successful header-availability searches.
    // Compare actual inclusions separately, retaining every dependency for rebuilds.
    let HeaderWitness { included: witnessed_headers, dependencies: extra_dependencies } =
        split_header_witness(&witnessed, &preprocessing.stderr)?;
    let driver_identities = witnessed_headers
        .iter()
        .chain(std::iter::once(&header))
        .map(|path| absolute_path(path))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if library_files != driver_identities {
        let only_driver = driver_identities.difference(&library_files).collect::<Vec<_>>();
        let only_library = library_files.difference(&driver_identities).collect::<Vec<_>>();
        return Err(FrontendError::Environment(format!(
            "compiler and libclang included different files; compiler-only: {only_driver:?}; library-only: {only_library:?}"
        )));
    }
    let predefines = verify_predefines(scanner, &compiler, &arguments)?;
    let target =
        target_facts(predefines, target.triple, target.pointer_width, &preprocessing.stderr)?;
    let environment = join_active(live, &inventory);
    let macro_dependencies = MacroDependencyGraph::from_environment_with_constants(
        &environment,
        &declarations.integer_constants,
    );
    let (signed_overflow, unsupported_options) =
        semantic_options(&arguments, &preprocessing.stderr)?;
    let mut input_files = driver_files;
    input_files.extend(driver_identities);
    input_files.extend(extra_dependencies);
    input_files.insert(requested_header);
    if let Some(library) = clang_sys::get_library() {
        input_files.insert(input_path(library.path())?);
        input_files.insert(absolute_path(library.path())?);
    }
    let inputs = build_inputs(&arguments, &preprocessing.stderr, input_files, search)?;
    Ok(FrontendOutput {
        profile: CompilationProfile {
            header,
            compiler: CompilerIdentity { executable: compiler, version, libclang_version },
            arguments,
            target,
            signed_overflow,
            unsupported_options,
            inputs,
        },
        environment,
        declarations,
        inventory,
        flavors: Flavors { skipped, ..Flavors::default() },
        dependencies: macro_dependencies,
    })
}

/// Return the driver's version line, refusing a release other than the loaded libclang's.
fn compatible_version(compiler: &Path, libclang_version: &str) -> Result<String, FrontendError> {
    let version = run_compiler(compiler, &["--version".into()])?.stdout;
    let version = version.lines().next().unwrap_or_default().to_owned();
    if version_major(&version) != version_major(libclang_version) {
        return Err(FrontendError::Environment(format!(
            "{} is {version}; the loaded library is {libclang_version}",
            compiler.display()
        )));
    }
    Ok(version)
}

/// One directory of a Clang driver's `#include <...>` search list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemIncludeDirectory {
    /// The directory as the driver reported it.
    pub path: PathBuf,
    /// Whether the driver searches the directory for frameworks rather than headers.
    pub framework: bool,
}

/// The Clang driver that inspection selects, with the system include directories it searches for
/// one target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemIncludes {
    /// The selected driver, whose release matches the loaded libclang.
    pub compiler: PathBuf,
    /// The driver's `#include <...>` search list, in search order.
    pub directories: Vec<SystemIncludeDirectory>,
}

/// Select the driver that [`inspect_with_compiler_hint`] selects for the same preferences and
/// report the system include directories it searches under `arguments`.
pub(crate) fn system_includes(
    arguments: &[String],
    preferred_compiler: Option<&Path>,
    configured_compiler: Option<&Path>,
) -> Result<SystemIncludes, FrontendError> {
    let arguments = prepare_arguments(arguments)?;
    validate_arguments(&arguments)?;
    let libclang_version = clang::get_version();
    let CompilerSelection { executable, .. } =
        find_compiler(preferred_compiler, configured_compiler, &libclang_version)?;
    compatible_version(&executable, &libclang_version)?;
    let directories = driver_system_includes(&executable, &arguments)?;
    Ok(SystemIncludes { compiler: executable, directories })
}

/// Preprocess an empty C input verbosely and read the driver's `#include <...>` search list.
fn driver_system_includes(
    compiler: &Path,
    arguments: &[String],
) -> Result<Vec<SystemIncludeDirectory>, FrontendError> {
    let output = run_compiler_with_input(
        compiler,
        &driver_arguments(arguments, &["-E", "-v", "-"], None),
        Some(String::new()),
        None,
    )?;
    validate_driver_configuration(&output.stderr)?;
    let lines = output
        .stderr
        .lines()
        .skip_while(|line| !line.starts_with("#include <...> search starts here:"))
        .skip(1);
    let mut directories = Vec::new();
    for line in lines {
        let line = line.trim();
        if line == "End of search list." {
            return Ok(directories);
        }
        let (path, framework) = match line.strip_suffix(" (framework directory)") {
            Some(path) => (path, true),
            None => (line, false),
        };
        directories.push(SystemIncludeDirectory { path: path.into(), framework });
    }
    Err(FrontendError::Output(format!(
        "{} did not report a complete #include <...> search list",
        compiler.display()
    )))
}

/// Prove facts that need the complete frontend snapshot: local inline definitions, bitfield
/// access and compiler builtins.
fn prove_snapshot_facts(
    scanner: &MacroScanner,
    frontend: &mut FrontendOutput,
) -> Result<(), FrontendError> {
    let definitions::Proved { definitions, offsets } = definitions::prove(scanner, frontend)?;
    for (name, definition) in definitions {
        let info = frontend
            .declarations
            .function_signatures
            .get_mut(&name)
            .expect("definition proof refers to a catalogued declaration");
        info.definition_available = true;
        info.definition = definition;
    }
    // The proof above compares inline bodies with the headers' own final macros. The passes
    // below, and every later one, see the macros both build flavors generate.
    flavors::reconcile(scanner, frontend, &offsets)?;
    frontend.declarations.bitfields = bitfields::probe(scanner, frontend)?;
    let builtins = builtins::prove(scanner, frontend)?;
    frontend.declarations.builtins = builtins.supported;
    frontend.declarations.builtin_unavailable = builtins.unavailable;
    Ok(())
}

/// Resolve a filesystem identity for comparison and rebuild tracking without reusing it as include
/// lookup spelling.
fn absolute_path(path: &Path) -> Result<PathBuf, FrontendError> {
    path.canonicalize().map_err(|source| FrontendError::FileIo { path: path.into(), source })
}

/// Make an input spelling absolute while retaining symlink-sensitive include lookup behavior.
fn input_path(path: &Path) -> Result<PathBuf, FrontendError> {
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .map_err(|source| FrontendError::FileIo { path: path.into(), source })
    }
}

/// Reject non-UTF-8 compiler paths before passing them through the string-based driver interface.
fn path_string(path: &Path) -> Result<&str, FrontendError> {
    path.to_str()
        .ok_or_else(|| FrontendError::Arguments(format!("path {} is not UTF-8", path.display())))
}

/// Render the contents of a quoted C include without treating header names as C string literals.
/// Windows separators and verbatim prefixes are normalized for Clang; on Unix, backslashes are
/// ordinary filename bytes and remain literal. Delimiters and line breaks cannot be escaped in a
/// header-name token, so they are rejected instead of permitting an injected directive.
pub fn c_header_path(path: &Path) -> Result<String, FrontendError> {
    let spelling = path_string(path)?;
    if spelling.contains(['"', '\n', '\r', '\0']) {
        return Err(FrontendError::Arguments("invalid C include header path".into()));
    }
    if cfg!(windows) {
        let spelling = if let Some(unc) = spelling.strip_prefix("\\\\?\\UNC\\") {
            format!("//{unc}")
        } else {
            spelling.strip_prefix("\\\\?\\").unwrap_or(spelling).to_owned()
        };
        Ok(spelling.replace('\\', "/"))
    } else {
        Ok(spelling.to_owned())
    }
}

/// Change-sensitive driver lookup history, including absent candidates whose creation could change
/// tool selection.
#[derive(Default)]
struct CompilerSearch {
    /// Observed or change-sensitive file inputs retained for content fingerprinting and rebuild
    /// invalidation.
    files: BTreeSet<PathBuf>,
    /// Whether any compiler hint needed PATH lookup, making that environment value relevant.
    searched_path: bool,
    /// Direct directory hints whose later replacement can make them valid executables.
    required_directories: BTreeSet<PathBuf>,
}

/// The chosen compatible executable together with the lookup dependencies that establish its
/// preference.
pub(crate) struct CompilerSelection {
    /// The compatible Clang driver chosen for preprocessing and typed probe checks.
    pub(crate) executable: PathBuf,
    /// Lookup dependencies needed to invalidate the selected driver when preference changes.
    search: CompilerSearch,
}

/// Combine explicit overrides, PostgreSQL hints, adjacent tools, and PATH roots into a compatible
/// driver search.
pub(crate) fn find_compiler(
    preferred: Option<&Path>,
    configured: Option<&Path>,
    library_version: &str,
) -> Result<CompilerSelection, FrontendError> {
    let explicit =
        preferred.map(PathBuf::from).or_else(|| std::env::var_os("CLANG_PATH").map(PathBuf::from));
    let major = version_major(library_version).ok_or_else(|| {
        FrontendError::CompilerUnavailable(format!(
            "unrecognized libclang version {library_version}"
        ))
    })?;
    let adjacent =
        clang_sys::get_library().and_then(|library| {
            library.path().parent().and_then(Path::parent).map(|prefix| {
                prefix.join("bin").join(format!("clang{}", std::env::consts::EXE_SUFFIX))
            })
        });
    let search_roots = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    select_compiler(explicit.as_deref(), configured, adjacent.as_deref(), major, &search_roots)
}

/// Apply driver preference in order while retaining searches whose later changes could select a
/// different executable.
fn select_compiler(
    explicit: Option<&Path>,
    configured: Option<&Path>,
    adjacent: Option<&Path>,
    major: u32,
    search_roots: &[PathBuf],
) -> Result<CompilerSelection, FrontendError> {
    let mut search = CompilerSearch::default();
    if let Some(explicit) = explicit {
        let executable = search.resolve(explicit, search_roots)?.ok_or_else(|| {
            search.track(FrontendError::CompilerUnavailable(explicit.display().to_string()))
        })?;
        return Ok(CompilerSelection { executable, search });
    }
    let names = [
        format!("clang-{major}{}", std::env::consts::EXE_SUFFIX),
        format!("clang{}", std::env::consts::EXE_SUFFIX),
    ];
    for candidate in configured.into_iter().chain(adjacent).chain(names.iter().map(Path::new)) {
        let Some(executable) = search.resolve(candidate, search_roots)? else { continue };
        match run_compiler(&executable, &["--version".into()]) {
            Ok(output) if version_major(&output.stdout) == Some(major) => {
                return Ok(CompilerSelection { executable, search });
            }
            // A killed version query says nothing about this candidate. Passing over it would
            // let load select a lower-preference compiler.
            Err(error @ FrontendError::CompilerTerminated { .. }) => {
                return Err(search.track(error));
            }
            _ => {}
        }
    }
    Err(search.track(FrontendError::CompilerUnavailable(format!(
        "no executable matches libclang major {major}; set CLANG_PATH"
    ))))
}

/// Record executable spelling, identity, and lookup roots during driver preference resolution.
impl CompilerSearch {
    /// Resolve a direct executable or PATH name and record both successful and change-sensitive
    /// lookup locations.
    fn resolve(
        &mut self,
        path: &Path,
        search_roots: &[PathBuf],
    ) -> Result<Option<PathBuf>, FrontendError> {
        if path.components().count() > 1 || path.is_absolute() {
            let path = input_path(path)?;
            if path.is_dir() {
                // A non-file hint can become an executable after replacement.
                self.required_directories.insert(path.clone());
                if let Ok(identity) = path.canonicalize() {
                    self.required_directories.insert(identity);
                }
            } else {
                self.record_file(&path);
            }
            return Ok(path.is_file().then_some(path));
        }
        self.searched_path = true;
        for root in search_roots {
            let candidate = input_path(root)?.join(path);
            // As in execvp, a root whose search permission is denied cannot supply a driver.
            // Its candidates can be neither fingerprinted nor watched, so they are not inputs.
            if candidate
                .metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
            {
                continue;
            }
            if candidate.is_dir() {
                self.required_directories.insert(candidate.clone());
            } else {
                // Missing candidates are change-sensitive files too: creating a
                // higher-priority executable must invalidate this selection.
                self.record_file(&candidate);
            }
            if candidate.is_file() {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    /// Track the requested executable spelling and any current canonical identity for rebuild
    /// invalidation.
    fn record_file(&mut self, path: &Path) {
        self.files.insert(path.to_owned());
        if let Ok(identity) = path.canonicalize() {
            self.files.insert(identity);
        }
    }

    /// Attach this lookup to a failure that followed it. A caller that caches the failure must
    /// retry it after an examined candidate is created or replaced, or after PATH changes when
    /// it was searched.
    /// If the lookup itself cannot be recorded, report that failure as a successful inspection
    /// would.
    fn track(&self, error: FrontendError) -> FrontendError {
        match build_inputs(&[], "", BTreeSet::new(), self) {
            Ok(inputs) => {
                FrontendError::WithInputs { error: Box::new(error), inputs: Box::new(inputs) }
            }
            Err(recording) => recording,
        }
    }
}

/// Keep diagnostic ownership independent of user diagnostic-display flags.
pub(crate) fn normalized_arguments(arguments: &[String]) -> Vec<String> {
    let mut arguments = arguments.to_vec();
    arguments.extend(
        [
            "-ferror-limit=0",
            "-fmacro-backtrace-limit=0",
            "-fno-color-diagnostics",
            "-fdiagnostics-format=clang",
            "-fcaret-diagnostics",
            "-fshow-column",
            "-fshow-source-location",
            "-fmessage-length=0",
        ]
        .map(str::to_owned),
    );
    arguments
}

/// Classify a failed batch of optional probe candidates whose witnesses carry
/// `#line 1 "{file}{index}"` presumed files. Returns the sorted `selected` candidates that own a
/// driver error; requires [`normalized_arguments`] so no error limit hides an owner. An empty set
/// means no failure has an owner and the caller bisects: libclang-only failures, and diagnostics
/// over the output budget, which no error limit bounds but halving the batch reduces. Other
/// errors are returned.
fn failure_owners(
    error: FrontendError,
    file: &str,
    selected: &[usize],
) -> Result<BTreeSet<usize>, FrontendError> {
    match error {
        FrontendError::CompilerFailed { diagnostics, .. } => Ok(diagnostics
            .lines()
            .filter(|line| line.contains(": error: ") || line.contains(": fatal error: "))
            .filter_map(|line| line.strip_prefix(file)?.split_once(':')?.0.parse().ok())
            .filter(|index| selected.binary_search(index).is_ok())
            .collect()),
        FrontendError::OutputLimit(_) | FrontendError::Discovery(crate::Error::Diagnostics(_)) => {
            Ok(BTreeSet::new())
        }
        error => Err(error),
    }
}

/// Build a C-mode invocation from recorded flags and phase-specific options without changing the
/// inspected input profile.
pub(crate) fn driver_arguments(
    arguments: &[String],
    options: &[&str],
    header: Option<&Path>,
) -> Vec<String> {
    let mut all = vec!["-x".into(), "c".into()];
    all.extend_from_slice(arguments);
    all.extend(options.iter().map(|option| (*option).to_owned()));
    if let Some(header) = header {
        // The public entry point validated this path before constructing commands.
        all.push(header.to_str().expect("analysis header is UTF-8").into());
    }
    all
}

/// Run a bounded driver preprocessing phase against the selected header using validated path
/// spelling.
pub(crate) fn preprocess(
    compiler: &Path,
    header: &Path,
    arguments: &[String],
    options: &[&str],
) -> Result<CompilerOutput, FrontendError> {
    path_string(header)?;
    run_compiler(compiler, &driver_arguments(arguments, options, Some(header)))
}

/// Recover the effective frontend target from the driver command instead of assuming the generator
/// host target.
pub(crate) fn compiler_triple(verbose: &str) -> Result<String, FrontendError> {
    for line in verbose.lines() {
        let Some(arguments) = shlex::split(line) else { continue };
        if arguments.iter().any(|argument| argument == "-cc1")
            && let Some(pair) = arguments.windows(2).find(|pair| pair[0] == "-triple")
        {
            return Ok(pair[1].clone());
        }
    }
    Err(FrontendError::Output("Clang verbose output did not identify its frontend target".into()))
}

/// Distinguish physical inclusions from dependency-only entries prepended by Clang's header writer.
struct HeaderWitness {
    /// Actual preprocessing files whose identities must match libclang exactly.
    included: BTreeSet<PathBuf>,
    /// Explicit frontend dependency entries, retained for content and symlink invalidation.
    dependencies: BTreeSet<PathBuf>,
}

/// Recognize only the leading dependency records declared by this invocation's effective cc1 argv.
/// Clang prints `-fdepfile-entry` inputs, including Darwin SDKSettings.json, before its inclusion
/// callbacks even though they are not C headers. Matching that ordered prefix avoids discarding
/// an actual include of the same file or accepting arbitrary driver-only headers.
fn split_header_witness(witness: &str, verbose: &str) -> Result<HeaderWitness, FrontendError> {
    if !witness.is_empty() && !witness.ends_with('\n') {
        return Err(FrontendError::Output("unfinished header inclusion witness".into()));
    }
    let mut records = witness.lines();
    let mut dependencies = BTreeSet::new();
    for argument in frontend_arguments(verbose)? {
        let Some(path) = argument.strip_prefix("-fdepfile-entry=") else { continue };
        let dependency = input_path(Path::new(path))?;
        let record = records
            .next()
            .ok_or_else(|| FrontendError::Output("missing frontend dependency witness".into()))?;
        let witnessed = parse_header_witness_path(record)?;
        if absolute_path(&dependency)? != absolute_path(&witnessed)? {
            return Err(FrontendError::Environment(format!(
                "frontend dependency {} differs from its header-writer prefix {}",
                dependency.display(),
                witnessed.display()
            )));
        }
        // Retain both spellings: either symlink can change. Consume duplicate prefix records
        // before deduplicating actual inclusions, without retaining a vector of repeated paths.
        dependencies.extend([dependency, witnessed]);
    }
    let included = records.map(parse_header_witness_path).collect::<Result<_, _>>()?;
    Ok(HeaderWitness { included, dependencies })
}

/// Decode one header-writer path without losing spaces or native path separators.
/// Clang applies Lexer::Stringify without surrounding quotes: backslashes and double quotes
/// are escaped. Newline/carriage-return paths have an ambiguous encoding and are refused.
fn parse_header_witness_path(record: &str) -> Result<PathBuf, FrontendError> {
    let mut path = String::with_capacity(record.len());
    let mut characters = record.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.next() {
                Some(escaped @ ('\\' | '"')) => path.push(escaped),
                _ => {
                    return Err(FrontendError::Output(
                        "unsupported or unfinished header filename escape".into(),
                    ));
                }
            },
            '"' | '\r' | '\0' => {
                return Err(FrontendError::Output("invalid header filename witness".into()));
            }
            character => path.push(character),
        }
    }
    if path.is_empty() {
        return Err(FrontendError::Output("empty header filename witness".into()));
    }
    input_path(Path::new(&path))
}

/// Replay the final macro dump through libclang with protected line endings to recover lexical token
/// categories.
pub(crate) fn tokenize_snapshot(
    scanner: &MacroScanner,
    contents: &str,
    arguments: &[String],
) -> Result<Vec<MacroDefinition>, FrontendError> {
    // Clang emits one complete definition per dump line. A literal terminal
    // backslash must not splice that line into the next definition when replayed.
    /// Seed a comment marker that prevents terminal backslashes from joining adjacent macro-dump
    /// definitions.
    const PREFIX: &str = "/*__pgrx_c_snapshot_end_";
    let occupied = contents
        .match_indices(PREFIX)
        .filter_map(|(offset, _)| {
            let suffix = &contents[offset + PREFIX.len()..];
            let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
            suffix[digits..]
                .starts_with("__*/")
                .then(|| suffix[..digits].parse::<usize>().ok())
                .flatten()
        })
        .collect::<HashSet<_>>();
    let mut number = 0;
    while occupied.contains(&number) {
        number += 1;
    }
    let marker = format!("{PREFIX}{number}__*/");
    let mut protected = String::new();
    for line in contents.lines() {
        protected.push_str(line);
        protected.push(' ');
        protected.push_str(&marker);
        protected.push('\n');
    }
    // Macro dumps contain no declarations. Strict ISO modes reject an otherwise
    // empty translation unit; a fresh declaration keeps token replay valid without
    // introducing or changing any active macro definition.
    let mut declaration = format!("__pgrx_c_snapshot_declaration_{number}");
    while contents.contains(&declaration) {
        number += 1;
        declaration = format!("__pgrx_c_snapshot_declaration_{number}");
    }
    protected.push_str(&format!("typedef int {declaration};\n"));
    let header = std::env::temp_dir().join("pgrx-c-macros-snapshot.h");
    // Replay declarations in the inspected dialect, without replaying command-line
    // definitions or forced headers over the already final macro snapshot.
    let mut replay = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if matches!(argument.as_str(), "-D" | "-U" | "-include" | "-imacros") {
            arguments.next();
        } else if !["-D", "-U", "-include", "-imacros"]
            .iter()
            .any(|prefix| argument.starts_with(prefix))
        {
            replay.push(argument.clone());
        }
    }
    replay.extend(["-undef".into(), "-Wno-builtin-macro-redefined".into()]);
    let inventory = scanner.scan_unsaved(&header, &protected, &replay)?;
    Ok(inventory
        .macros
        .into_iter()
        .filter(|definition| definition.main_file)
        .map(|mut definition| {
            definition
                .tokens
                .retain(|token| token.kind != TokenKind::Comment || token.spelling != marker);
            definition
        })
        .collect())
}

/// Build the lexical definition key used to join a final active macro with physical discovery
/// history.
fn signature(definition: &MacroDefinition) -> (bool, Vec<&str>) {
    (
        definition.kind == MacroKind::FunctionLike,
        definition
            .tokens
            .iter()
            .filter(|token| token.kind != TokenKind::Comment)
            .map(|token| token.spelling.as_str())
            .collect(),
    )
}

/// Reconcile final replacement signatures with physical or source-less discovery origins.
/// Distinct matching header origins remain ambiguous; repeated compiler/command-line
/// observations do not invent competing physical ownership, and a compiler predefine yields
/// to a header that repeats it.
fn join_active(live: Vec<MacroDefinition>, inventory: &MacroInventory) -> MacroEnvironment {
    let mut history = HashMap::<_, (Vec<_>, HashSet<_>)>::new();
    for definition in &inventory.macros {
        let (definitions, locations) = history.entry(signature(definition)).or_default();
        // One exact replacement signature can be observed repeatedly through an unguarded
        // header or identical command-line definitions. A source-less observation has one
        // context identity, distinct from every physical (file, offset) definition. The final
        // driver dump selects the signature; collapsing None never assigns it a header origin.
        if !locations
            .insert(definition.location.as_ref().map(|location| (&location.file, location.offset)))
        {
            continue;
        }
        definitions.push(definition);
    }
    // Compiler predefines precede every header, so a header definition with the same
    // replacement is the live one. glibc's <stdint.h> repeats Clang 20's __INT64_C this way.
    for (definitions, _) in history.values_mut() {
        if definitions.iter().any(|definition| !definition.builtin) {
            definitions.retain(|definition| !definition.builtin);
        }
    }
    let mut environment = MacroEnvironment::default();
    for mut definition in live {
        let matches = history.get(&signature(&definition)).map(|(definitions, _)| definitions);
        let (original, provenance) = match matches.map(Vec::as_slice).unwrap_or_default() {
            [original] => (Some((**original).clone()), ActiveProvenance::Resolved),
            [] => (None, ActiveProvenance::Unresolved),
            matches => (
                Some((**matches.last().expect("matching history is nonempty")).clone()),
                ActiveProvenance::Ambiguous(
                    matches.iter().filter_map(|original| original.provenance.clone()).collect(),
                ),
            ),
        };
        if let Some(original) = original {
            definition = original;
        } else {
            definition.provenance = None;
            definition.location = None;
            definition.main_file = false;
        }
        environment.active.insert(definition.name.clone(), ActiveMacro { definition, provenance });
    }
    environment
}

/// Copy top-level declarations and include identities before the translation unit releases its Clang
/// handles.
fn collect_declarations(unit: &TranslationUnit<'_>) -> (DeclarationCatalog, BTreeSet<PathBuf>) {
    let mut catalog = DeclarationCatalog::default();
    let mut included = BTreeSet::new();
    unit.get_entity().visit_children(|entity, parent| {
        if entity.get_kind() == EntityKind::InclusionDirective {
            if let Some(file) = entity.get_file() {
                included.insert(file.get_path());
            }
            return EntityVisitResult::Continue;
        }
        match entity.get_kind() {
            EntityKind::TypedefDecl => {
                if let (Some(name), Some(ty)) =
                    (entity.get_name(), entity.get_typedef_underlying_type())
                {
                    let mut info = type_info(ty);
                    if entity.has_attributes() {
                        info.category = TypeCategory::Other;
                    }
                    catalog.types.insert(name, info);
                }
            }
            EntityKind::StructDecl | EntityKind::UnionDecl | EntityKind::EnumDecl => {
                if let Some(ty) = entity.get_type() {
                    let info = type_info(ty);
                    if info.size.is_some() || !catalog.types.contains_key(&info.spelling) {
                        catalog.types.insert(info.spelling.clone(), info);
                    }
                }
                return EntityVisitResult::Recurse;
            }
            EntityKind::EnumConstantDecl => {
                if let (Some(name), Some(ty), Some((signed, unsigned))) =
                    (entity.get_name(), entity.get_type(), entity.get_enum_constant_value())
                {
                    let value_type = if ty.get_canonical_type().get_kind() == TypeKind::Enum {
                        ty.get_declaration()
                            .and_then(|declaration| declaration.get_enum_underlying_type())
                            .unwrap_or(ty)
                    } else {
                        ty
                    };
                    if value_type.get_sizeof().is_ok_and(|size| size <= 8) {
                        let value = if value_type.get_canonical_type().is_unsigned_integer() {
                            IntegerValue::Unsigned(unsigned)
                        } else {
                            IntegerValue::Signed(signed)
                        };
                        if let Some(enumeration) = parent.get_type() {
                            catalog
                                .enumerations
                                .entry(enumeration.get_canonical_type().get_display_name())
                                .or_default()
                                .push(name.clone());
                        }
                        catalog.integer_constants.insert(
                            name,
                            IntegerConstant { ty: type_info(ty), value, literal: None },
                        );
                    }
                }
            }
            EntityKind::VarDecl | EntityKind::FunctionDecl => {
                if let (Some(name), Some(ty)) = (entity.get_name(), entity.get_type()) {
                    if entity.get_kind() == EntityKind::FunctionDecl {
                        catalog.functions.insert(name, type_info(ty));
                    } else {
                        catalog.variables.insert(name, type_info(ty));
                    }
                }
            }
            _ => {}
        }
        EntityVisitResult::Continue
    });
    types::collect(unit, &mut catalog);
    (catalog, included)
}

/// Copy representation, qualifiers, and canonical C identity from a live Clang type for downstream
/// checks.
pub(crate) fn type_info(ty: Type<'_>) -> TypeInfo {
    let canonical = ty.get_canonical_type();
    let category = if has_type_attributes(ty) {
        TypeCategory::Other
    } else if let Some(integer) = integer_kind(canonical.get_kind()) {
        TypeCategory::Integer(integer)
    } else {
        match canonical.get_kind() {
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => TypeCategory::Floating,
            TypeKind::Pointer => TypeCategory::Pointer,
            TypeKind::Record => TypeCategory::Record,
            TypeKind::Enum => TypeCategory::Enum,
            TypeKind::FunctionPrototype | TypeKind::FunctionNoPrototype => TypeCategory::Function,
            TypeKind::Void => TypeCategory::Void,
            _ => TypeCategory::Other,
        }
    };
    TypeInfo {
        spelling: ty.get_display_name(),
        canonical_spelling: canonical.get_display_name(),
        category,
        size: ty.get_sizeof().ok().map(|size| size as u64),
        alignment: ty.get_alignof().ok().map(|size| size as u64),
        is_const: ty.is_const_qualified() || canonical.is_const_qualified(),
        is_volatile: ty.is_volatile_qualified() || canonical.is_volatile_qualified(),
    }
}

// Canonicalization can erase arithmetic-affecting attributes on a typedef or an alias.
// Keep such types outside the integer family until their semantics are modeled.
/// Reject type spellings with attributes that ordinary canonical type facts cannot fully model.
fn has_type_attributes(mut ty: Type<'_>) -> bool {
    for _ in 0..64 {
        match ty.get_kind() {
            TypeKind::Attributed => return true,
            TypeKind::Elaborated => {
                let Some(named) = ty.get_elaborated_type() else { return true };
                ty = named;
                continue;
            }
            _ => {}
        }
        let Some(declaration) = ty.get_declaration() else {
            return false;
        };
        if declaration.has_attributes() {
            let attributes = declaration
                .get_children()
                .into_iter()
                .filter(|child| child.is_attribute())
                .collect::<Vec<_>>();
            // Record field offsets, size and alignment describe these layout
            // attributes. Arithmetic typedef attributes still need their own model.
            if ty.get_canonical_type().get_kind() != TypeKind::Record
                || attributes.is_empty()
                || attributes.iter().any(|attribute| {
                    !matches!(
                        attribute.get_kind(),
                        EntityKind::PackedAttr | EntityKind::AlignedAttr
                    )
                })
            {
                return true;
            }
        }
        if ty.get_kind() != TypeKind::Typedef {
            return false;
        }
        let Some(underlying) = declaration.get_typedef_underlying_type() else {
            return true;
        };
        ty = underlying;
    }
    true
}

/// Classify a fundamental Clang integer kind without collapsing equal-width C identities.
fn integer_kind(kind: TypeKind) -> Option<IntegerKind> {
    Some(match kind {
        TypeKind::Bool => IntegerKind::Bool,
        TypeKind::CharS | TypeKind::CharU => IntegerKind::Char,
        TypeKind::SChar => IntegerKind::SignedChar,
        TypeKind::UChar => IntegerKind::UnsignedChar,
        TypeKind::Short => IntegerKind::Short,
        TypeKind::UShort => IntegerKind::UnsignedShort,
        TypeKind::Int => IntegerKind::Int,
        TypeKind::UInt => IntegerKind::UnsignedInt,
        TypeKind::Long => IntegerKind::Long,
        TypeKind::ULong => IntegerKind::UnsignedLong,
        TypeKind::LongLong => IntegerKind::LongLong,
        TypeKind::ULongLong => IntegerKind::UnsignedLongLong,
        TypeKind::Int128 => IntegerKind::Int128,
        TypeKind::UInt128 => IntegerKind::UnsignedInt128,
        _ => return None,
    })
}

/// Target witnesses agreed by driver preprocessing and typed libclang probes before profile
/// construction.
struct VerifiedPredefines {
    /// Final target predefines observed by the driver and replayed through libclang.
    macros: Vec<MacroDefinition>,
    /// Typed fundamental C integer witnesses agreeing with driver predefines.
    integers: BTreeMap<IntegerKind, IntegerType>,
    /// Canonical unsigned C identity of sizeof/alignment results verified by both compiler paths.
    size_type: IntegerKind,
    /// Canonical signed C identity of pointer differences verified by both compiler paths.
    ptrdiff_type: IntegerKind,
    /// Actual C scalar/array type-operator results, distinct from ABI field storage alignment.
    preferred_alignments: BTreeMap<String, crate::PreferredAlignment>,
    /// Whether optional intrinsic offset witnesses passed without hiding required fact errors.
    offsetof_supported: bool,
    /// Whether supported ASCII characters and basic escapes match the bounded literal decoder.
    ascii_execution_charset: bool,
    /// Microsoft integer suffix types agreed by the compiler and libclang, when both accept them.
    microsoft_integer_types: Option<MicrosoftIntegerTypes>,
    /// Typed float representation facts awaiting semantic option reconciliation.
    floating_types: BTreeMap<FloatingKind, (u64, Option<u64>)>,
    /// The effective C floating evaluation mode, including excess-precision behavior.
    evaluation_method: i32,
    /// Native function-pointer layout agreed by driver assertions and libclang.
    function_pointer: crate::PointerLayout,
}

/// Require driver macros and typed libclang witnesses to agree on the target facts used by semantic
/// helpers.
fn verify_predefines(
    scanner: &MacroScanner,
    compiler: &Path,
    arguments: &[String],
) -> Result<VerifiedPredefines, FrontendError> {
    let mut without_includes = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == "-include" || argument == "-imacros" {
            arguments.next();
        } else if !argument.starts_with("-include") && !argument.starts_with("-imacros") {
            without_includes.push(argument.clone());
        }
    }
    let mut command = driver_arguments(&without_includes, &["-E", "-dM"], None);
    command.push("-".into());
    let dump = run_compiler(compiler, &command)?;
    let predefines = tokenize_snapshot(scanner, &dump.stdout, &without_includes)?;
    let actual: BTreeMap<_, _> =
        predefines.iter().map(|definition| (definition.name.as_str(), definition)).collect();
    for name in
        ["sizeof", "_Alignof", "__typeof__", "_Static_assert", "__builtin_types_compatible_p"]
    {
        if actual.contains_key(name) {
            return Err(FrontendError::Environment(format!(
                "compiler fundamental type proof requires unshadowed {name}"
            )));
        }
    }
    let probe_offsetof = !actual.keys().any(|name| {
        name.starts_with("__pgrx_c_offset_")
            || matches!(
                *name,
                "__builtin_offsetof"
                    | "__has_builtin"
                    | "struct"
                    | "first"
                    | "nested"
                    | "prefix"
                    | "values"
            )
    });
    let header = std::env::temp_dir().join("pgrx-c-macros-target.h");
    let fundamental_source = "\
typedef _Bool __pgrx_c_bool;\n\
typedef char __pgrx_c_char;\n\
typedef signed char __pgrx_c_schar;\n\
typedef unsigned char __pgrx_c_uchar;\n\
typedef short __pgrx_c_short;\n\
typedef unsigned short __pgrx_c_ushort;\n\
typedef int __pgrx_c_int;\n\
typedef unsigned int __pgrx_c_uint;\n\
typedef long __pgrx_c_long;\n\
typedef unsigned long __pgrx_c_ulong;\n\
typedef long long __pgrx_c_llong;\n\
typedef unsigned long long __pgrx_c_ullong;\n\
typedef __typeof__(sizeof(0)) __pgrx_c_size_type;\n\
typedef __typeof__((char *)0 - (char *)0) __pgrx_c_ptrdiff_type;\n\
typedef __typeof__(_Alignof(int)) __pgrx_c_align_type;\n\
typedef float __pgrx_c_float;\n\
typedef double __pgrx_c_double;\n\
typedef long double __pgrx_c_ldouble;\n\
typedef struct { float __pgrx_c_storage; } __pgrx_c_float_storage;\n\
typedef struct { double __pgrx_c_storage; } __pgrx_c_double_storage;\n\
typedef struct { long double __pgrx_c_storage; } __pgrx_c_ldouble_storage;\n\
typedef void (*__pgrx_c_function_pointer)(void);\n\
enum { __pgrx_c_float_eval_method = __FLT_EVAL_METHOD__ };\n\
#ifdef __SIZEOF_INT128__\n\
typedef __int128 __pgrx_c_i128;\n\
typedef unsigned __int128 __pgrx_c_u128;\n\
_Static_assert((((unsigned __int128)-1) >> 127) == 1, \"unsupported __int128 precision\");\n\
#endif\n";
    let ascii = ascii_character_predicate();
    let offsetof_source = if probe_offsetof {
        "\
#if __has_builtin(__builtin_offsetof)\n\
struct __pgrx_c_offset_nested { char prefix; unsigned long values[3]; };\n\
struct __pgrx_c_offset_probe { char first; struct __pgrx_c_offset_nested nested; };\n\
typedef __typeof__(__builtin_offsetof(struct __pgrx_c_offset_probe, first)) __pgrx_c_offset_type;\n\
enum { __pgrx_c_offset_first = __builtin_offsetof(struct __pgrx_c_offset_probe, first),\n\
__pgrx_c_offset_nested = __builtin_offsetof(struct __pgrx_c_offset_probe, nested),\n\
__pgrx_c_offset_indexed = __builtin_offsetof(struct __pgrx_c_offset_probe, nested.values[2]) };\n\
#endif\n"
    } else {
        ""
    };
    let mut fundamental_source =
        format!("{fundamental_source}\nenum {{ __pgrx_c_ascii = ({ascii}) }};\n{offsetof_source}");
    let alignment_probes = ALIGNMENT_PROBES
        .iter()
        .copied()
        .filter(|(_, spelling)| {
            !spelling.contains("__int128") || actual.contains_key("__SIZEOF_INT128__")
        })
        .collect::<Vec<_>>();
    for (marker, spelling) in &alignment_probes {
        fundamental_source.push_str(&format!("enum {{ __pgrx_c_alignment_{marker} = _Alignof({spelling}), __pgrx_c_array_alignment_{marker} = _Alignof({spelling}[2]), __pgrx_c_nested_array_alignment_{marker} = _Alignof({spelling}[2][2]) }};\n"));
    }
    let mut probe = driver_arguments(
        &without_includes,
        &[
            "-fsyntax-only",
            "-ferror-limit=0",
            "-fno-color-diagnostics",
            "-fdiagnostics-format=clang",
        ],
        None,
    );
    probe.push("-".into());
    let source = format!("_Static_assert(({ascii}), \"pgrx_ascii_execution_charset\");\n");
    let driver_ascii = match run_compiler_with_input(compiler, &probe, Some(source), None) {
        Ok(_) => true,
        Err(FrontendError::CompilerFailed { diagnostics, .. })
            if diagnostics.contains("pgrx_ascii_execution_charset") =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    // Clang accepts Microsoft sized integer suffixes only with Microsoft extensions. When the
    // compiler accepts them, libclang reports each literal's type and the compiler checks it.
    let microsoft_source = microsoft_literals()
        .map(|(width, unsigned)| {
            let literal = microsoft_literal(width, unsigned);
            format!("typedef __typeof__({literal}) __pgrx_msvc_{literal};\n")
        })
        .collect::<String>();
    let driver_microsoft =
        match run_compiler_with_input(compiler, &probe, Some(microsoft_source.clone()), None) {
            Ok(_) => true,
            Err(FrontendError::CompilerFailed { diagnostics, .. })
                if only_invalid_suffix_errors(&diagnostics) =>
            {
                false
            }
            Err(error) => return Err(error),
        };
    if driver_microsoft {
        fundamental_source.push_str(&microsoft_source);
    }
    let (
        inventory,
        (
            widths,
            floating_types,
            floating_record_alignments,
            library_ascii,
            evaluation_method,
            function_pointer,
            size_type,
            ptrdiff_type,
            preferred_alignments,
            offsetof,
            microsoft_observed,
        ),
    ) = scanner.with_translation_unit(
        &header,
        &without_includes,
        Some(&fundamental_source),
        |unit, inventory| {
            let mut widths = BTreeMap::new();
            let mut library_ascii = false;
            let mut floating_types = BTreeMap::new();
            let mut floating_record_alignments = BTreeMap::new();
            let mut evaluation_method = None;
            let mut function_pointer = None;
            let mut size_type = None;
            let mut ptrdiff_type = None;
            let mut alignment_values = BTreeMap::new();
            let mut align_type = None;
            let mut offsetof_type = None;
            let mut offsetof_values = BTreeMap::new();
            let mut offset_nested = None;
            let mut offset_record = None;
            let mut microsoft_observed = BTreeMap::new();
            unit.get_entity().visit_children(|entity, _| {
                if entity.get_kind() == EntityKind::TypedefDecl
                    && let Some(name) = entity.get_name()
                    && let Some(literal) = name.strip_prefix("__pgrx_msvc_")
                    && let Some(ty) = entity.get_typedef_underlying_type()
                {
                    microsoft_observed.insert(
                        literal.to_owned(),
                        integer_kind(ty.get_canonical_type().get_kind()),
                    );
                }
                if entity.get_kind() == EntityKind::EnumDecl {
                    entity.visit_children(|constant, _| {
                        if constant.get_name().as_deref() == Some("__pgrx_c_ascii") {
                            library_ascii = constant
                                .get_enum_constant_value()
                                .is_some_and(|(value, _)| value == 1);
                        } else if constant.get_name().as_deref()
                            == Some("__pgrx_c_float_eval_method")
                        {
                            evaluation_method = constant
                                .get_enum_constant_value()
                                .and_then(|(value, _)| i32::try_from(value).ok());
                        } else if let Some(name) = constant.get_name()
                            && (name.starts_with("__pgrx_c_alignment_")
                                || name.starts_with("__pgrx_c_array_alignment_")
                                || name.starts_with("__pgrx_c_nested_array_alignment_"))
                            && let Some((value, _)) = constant.get_enum_constant_value()
                            && let Ok(value) = u64::try_from(value)
                        {
                            alignment_values.insert(name, value);
                        } else if let Some(name) = constant.get_name()
                            && matches!(
                                name.as_str(),
                                "__pgrx_c_offset_first"
                                    | "__pgrx_c_offset_nested"
                                    | "__pgrx_c_offset_indexed"
                            )
                            && let Some((value, _)) = constant.get_enum_constant_value()
                            && let Ok(value) = u64::try_from(value)
                        {
                            offsetof_values.insert(name, value);
                        }
                        EntityVisitResult::Continue
                    });
                }
                if entity.get_kind() == EntityKind::StructDecl {
                    match entity.get_name().as_deref() {
                        Some("__pgrx_c_offset_nested") => offset_nested = entity.get_type(),
                        Some("__pgrx_c_offset_probe") => offset_record = entity.get_type(),
                        _ => {}
                    }
                }
                if entity.get_kind() == EntityKind::TypedefDecl
                    && entity.get_name().is_some_and(|name| name.starts_with("__pgrx_c_"))
                    && let Some(ty) =
                        entity.get_typedef_underlying_type().map(|ty| ty.get_canonical_type())
                {
                    let storage_kind = match entity.get_name().as_deref() {
                        Some("__pgrx_c_float_storage") => Some(FloatingKind::Float),
                        Some("__pgrx_c_double_storage") => Some(FloatingKind::Double),
                        Some("__pgrx_c_ldouble_storage") => Some(FloatingKind::LongDouble),
                        _ => None,
                    };
                    if let (Some(kind), Ok(alignment)) = (storage_kind, ty.get_alignof()) {
                        floating_record_alignments.insert(kind, alignment as u64);
                    }
                    match entity.get_name().as_deref() {
                        Some("__pgrx_c_size_type") => size_type = integer_kind(ty.get_kind()),
                        Some("__pgrx_c_ptrdiff_type") => ptrdiff_type = integer_kind(ty.get_kind()),
                        Some("__pgrx_c_align_type") => align_type = integer_kind(ty.get_kind()),
                        Some("__pgrx_c_offset_type") => offsetof_type = integer_kind(ty.get_kind()),
                        _ => {}
                    }
                    if entity.get_name().as_deref() == Some("__pgrx_c_function_pointer")
                        && let (Ok(size), Ok(alignment)) = (ty.get_sizeof(), ty.get_alignof())
                    {
                        function_pointer = Some(crate::PointerLayout {
                            size: size as u64,
                            alignment: alignment as u64,
                        });
                    }
                    if let (Some(kind), Ok(size)) = (integer_kind(ty.get_kind()), ty.get_sizeof()) {
                        widths.insert(kind, (size, ty.get_kind() == TypeKind::CharS));
                    }
                    let kind = match ty.get_kind() {
                        TypeKind::Float => Some(FloatingKind::Float),
                        TypeKind::Double => Some(FloatingKind::Double),
                        TypeKind::LongDouble => Some(FloatingKind::LongDouble),
                        _ => None,
                    };
                    if let (Some(kind), Ok(size)) = (kind, ty.get_sizeof()) {
                        floating_types.insert(
                            kind,
                            (size as u64, ty.get_alignof().ok().map(|align| align as u64)),
                        );
                    }
                }
                EntityVisitResult::Continue
            });
            if align_type != size_type {
                return Err(Error::InvalidInput(
                    "libclang sizeof and _Alignof canonical result identities differ".into(),
                ));
            }
            let mut preferred_alignments = BTreeMap::new();
            for (marker, _) in &alignment_probes {
                let scalar = alignment_values.get(&format!("__pgrx_c_alignment_{marker}"));
                let array = alignment_values.get(&format!("__pgrx_c_array_alignment_{marker}"));
                let nested =
                    alignment_values.get(&format!("__pgrx_c_nested_array_alignment_{marker}"));
                let (Some(&scalar), Some(&array), Some(&nested)) = (scalar, array, nested) else {
                    return Err(Error::InvalidInput(format!(
                        "missing preferred C alignment witness for {marker}"
                    )));
                };
                if !scalar.is_power_of_two() || !array.is_power_of_two() || nested != array {
                    return Err(Error::InvalidInput(format!(
                        "unsupported scalar/array C alignment witnesses for {marker}"
                    )));
                }
                preferred_alignments
                    .insert((*marker).to_owned(), crate::PreferredAlignment { scalar, array });
            }
            let offsetof = (|| {
                let nested = offset_nested?;
                let record = offset_record?;
                let first = record.get_offsetof("first").ok()? as u64;
                let nested_offset = record.get_offsetof("nested").ok()? as u64;
                let values = nested.get_offsetof("values").ok()? as u64;
                // Clang offsets use bits; predefines establish how many comprise a C byte.
                let bits = macro_number(&actual, "__CHAR_BIT__").ok()?;
                if bits == 0 {
                    return None;
                }
                let indexed = nested_offset.checked_add(values)?.checked_add(
                    (widths.get(&IntegerKind::UnsignedLong)?.0 as u64)
                        .checked_mul(bits)?
                        .checked_mul(2)?,
                )?;
                let expected = [first, nested_offset, indexed];
                if offsetof_type != size_type {
                    return None;
                }
                for (name, offset) in
                    ["__pgrx_c_offset_first", "__pgrx_c_offset_nested", "__pgrx_c_offset_indexed"]
                        .into_iter()
                        .zip(expected)
                {
                    if offsetof_values.get(name)?.checked_mul(bits)? != offset {
                        return None;
                    }
                }
                Some(expected)
            })();
            Ok((
                inventory,
                (
                    widths,
                    floating_types,
                    floating_record_alignments,
                    library_ascii,
                    evaluation_method,
                    function_pointer,
                    size_type,
                    ptrdiff_type,
                    preferred_alignments,
                    offsetof,
                    microsoft_observed,
                ),
            ))
        },
    )?;
    let mut expected: BTreeMap<_, _> =
        inventory.macros.iter().map(|definition| (definition.name.as_str(), definition)).collect();
    let mut overrides = BTreeMap::new();
    let mut arguments = without_includes.iter();
    while let Some(argument) = arguments.next() {
        let operation = match argument.as_str() {
            "-D" => arguments.next().map(|value| (true, value.as_str())),
            "-U" => arguments.next().map(|value| (false, value.as_str())),
            _ => argument
                .strip_prefix("-D")
                .map(|value| (true, value))
                .or_else(|| argument.strip_prefix("-U").map(|value| (false, value))),
        };
        if let Some((defined, value)) = operation {
            overrides.insert(macro_option_name(defined, value)?, defined);
        }
    }
    expected.retain(|name, _| overrides.get(name) != Some(&false));
    let differing: Vec<_> = actual
        .iter()
        .filter_map(|(name, definition)| {
            expected
                .get(name)
                .filter(|expected| signature(expected) == signature(definition))
                .is_none()
                .then_some(*name)
        })
        .chain(expected.keys().filter(|name| !actual.contains_key(**name)).copied())
        .collect();
    if !differing.is_empty() {
        return Err(FrontendError::Environment(format!(
            "compiler and libclang predefined macros differ: {}",
            differing.join(", ")
        )));
    }
    let evaluation_method = evaluation_method.ok_or_else(|| {
        FrontendError::Output("libclang did not establish __FLT_EVAL_METHOD__".into())
    })?;
    let function_pointer = function_pointer.ok_or_else(|| {
        FrontendError::Output("libclang did not establish the C function-pointer layout".into())
    })?;
    let size_type = size_type.ok_or_else(|| {
        FrontendError::Output("libclang did not establish the sizeof result identity".into())
    })?;
    let ptrdiff_type = ptrdiff_type.ok_or_else(|| {
        FrontendError::Output("libclang did not establish the pointer difference identity".into())
    })?;
    let ptrdiff_spelling = match ptrdiff_type {
        IntegerKind::SignedChar => "signed char",
        IntegerKind::Short => "short",
        IntegerKind::Int => "int",
        IntegerKind::Long => "long",
        IntegerKind::LongLong => "long long",
        IntegerKind::Int128 => "__int128",
        _ => {
            return Err(FrontendError::Environment(format!(
                "pointer difference has non-signed canonical result {ptrdiff_type:?}"
            )));
        }
    };
    let size_spelling = match size_type {
        IntegerKind::UnsignedChar => "unsigned char",
        IntegerKind::UnsignedShort => "unsigned short",
        IntegerKind::UnsignedInt => "unsigned int",
        IntegerKind::UnsignedLong => "unsigned long",
        IntegerKind::UnsignedLongLong => "unsigned long long",
        IntegerKind::UnsignedInt128 => "unsigned __int128",
        _ => {
            return Err(FrontendError::Environment(format!(
                "sizeof has non-unsigned canonical result {size_type:?}"
            )));
        }
    };
    let microsoft_integer_types =
        driver_microsoft.then(|| microsoft_integer_types(&microsoft_observed)).transpose()?;
    let mut float_source = format!(
        "_Static_assert(__FLT_EVAL_METHOD__ == {evaluation_method}, \"pgrx_float_evaluation_method\");\n"
    );
    float_source.push_str(&format!(
        "_Static_assert(__builtin_types_compatible_p(__typeof__(sizeof(0)), {size_spelling}), \"pgrx_size_type\");\n"
    ));
    float_source.push_str(&format!(
        "_Static_assert(__builtin_types_compatible_p(__typeof__((char *)0 - (char *)0), {ptrdiff_spelling}), \"pgrx_ptrdiff_type\");\n"
    ));
    float_source.push_str(&format!(
        "_Static_assert(__builtin_types_compatible_p(__typeof__(_Alignof(int)), {size_spelling}), \"pgrx_align_type\");\n"
    ));
    float_source.push_str(&format!("typedef void (*__pgrx_c_function_pointer)(void);\n_Static_assert(sizeof(__pgrx_c_function_pointer) == {}, \"pgrx_function_pointer_size\");\n_Static_assert(_Alignof(__pgrx_c_function_pointer) == {}, \"pgrx_function_pointer_alignment\");\n", function_pointer.size, function_pointer.alignment));
    for (kind, spelling) in [
        (FloatingKind::Float, "float"),
        (FloatingKind::Double, "double"),
        (FloatingKind::LongDouble, "long double"),
    ] {
        if let Some(&(size, _)) = floating_types.get(&kind) {
            float_source.push_str(&format!(
                "_Static_assert(sizeof({spelling}) == {size}, \"pgrx_float_size\");\n"
            ));
            let alignment = floating_record_alignments.get(&kind).ok_or_else(|| {
                FrontendError::Output(format!(
                    "libclang did not establish singleton-record alignment for {kind:?}"
                ))
            })?;
            // libclang's type layout reports ABI alignment. Some targets
            // give standalone scalar _Alignof a stronger preferred alignment
            // (i686 double is ABI4 but _Alignof8), so verify record storage
            // rather than equating those independently observable C facts.
            // Query the actual singleton record on both sides: packing flags
            // can reduce record alignment without changing scalar layout.
            float_source.push_str(&format!("_Static_assert(_Alignof(struct {{ {spelling} __pgrx_c_storage; }}) == {alignment}, \"pgrx_float_alignment\");\n"));
        }
    }
    for (marker, spelling) in &alignment_probes {
        let observed = preferred_alignments[*marker];
        float_source.push_str(&format!("_Static_assert(_Alignof({spelling}) == {}, \"pgrx_preferred_scalar_alignment\");\n_Static_assert(_Alignof({spelling}[2]) == {}, \"pgrx_preferred_array_alignment\");\n_Static_assert(_Alignof({spelling}[2][2]) == {}, \"pgrx_preferred_nested_array_alignment\");\n", observed.scalar, observed.array, observed.array));
    }
    if let Some(types) = &microsoft_integer_types {
        for (width, unsigned) in microsoft_literals() {
            let literal = microsoft_literal(width, unsigned);
            let spelling = crate::expansion::c_integer_name(types.kind(width, unsigned));
            float_source.push_str(&format!(
                "_Static_assert(__builtin_types_compatible_p(__typeof__({literal}), {spelling}), \"pgrx_microsoft_integer_type\");\n"
            ));
        }
    }
    if let Some(offsets) = offsetof {
        // Optional failures must be attributable to this final capability block.
        // Required fundamental assertions precede it, with diagnostic limits disabled.
        float_source.push_str("#line 1 \"pgrx_c_offsetof_proof\"\n");
        float_source.push_str(offsetof_source);
        float_source.push_str(&format!(
            "_Static_assert(__builtin_types_compatible_p(__typeof__(__builtin_offsetof(struct __pgrx_c_offset_probe, first)), {size_spelling}), \"pgrx_offsetof_type\");\n"
        ));
        for (designator, offset) in ["first", "nested", "nested.values[2]"].into_iter().zip(offsets)
        {
            float_source.push_str(&format!(
                "_Static_assert(__builtin_offsetof(struct __pgrx_c_offset_probe, {designator}) * __CHAR_BIT__ == {offset}, \"pgrx_offsetof_layout\");\n"
            ));
        }
    }
    let offsetof_supported =
        match run_compiler_with_input(compiler, &probe, Some(float_source), None) {
            Ok(_) => offsetof.is_some(),
            Err(FrontendError::CompilerFailed { diagnostics, .. })
                if offsetof.is_some() && only_offsetof_errors(&diagnostics) =>
            {
                false
            }
            Err(FrontendError::CompilerFailed { diagnostics, .. }) => {
                return Err(FrontendError::Environment(format!(
                    "compiler fundamental type facts differ from libclang: {diagnostics}"
                )));
            }
            Err(error) => return Err(error),
        };
    let bits = macro_number(&actual, "__CHAR_BIT__")?
        .try_into()
        .map_err(|_| FrontendError::Output("invalid CHAR_BIT".into()))?;
    let mut integers = BTreeMap::new();
    for (kind, (bytes, char_signed)) in widths {
        let bits = u32::try_from(bytes)
            .ok()
            .and_then(|bytes| bytes.checked_mul(bits))
            .ok_or_else(|| FrontendError::Output("integer storage width overflow".into()))?;
        let rank = match kind {
            IntegerKind::Bool => 0,
            IntegerKind::Char | IntegerKind::SignedChar | IntegerKind::UnsignedChar => 1,
            IntegerKind::Short | IntegerKind::UnsignedShort => 2,
            IntegerKind::Int | IntegerKind::UnsignedInt => 3,
            IntegerKind::Long | IntegerKind::UnsignedLong => 4,
            IntegerKind::LongLong | IntegerKind::UnsignedLongLong => 5,
            IntegerKind::Int128 | IntegerKind::UnsignedInt128 => 6,
        };
        let signed = match kind {
            IntegerKind::Char => char_signed,
            IntegerKind::SignedChar
            | IntegerKind::Short
            | IntegerKind::Int
            | IntegerKind::Long
            | IntegerKind::LongLong
            | IntegerKind::Int128 => true,
            _ => false,
        };
        integers.insert(kind, IntegerType { kind, bits, signed, rank });
    }
    if let Some(types) = &microsoft_integer_types {
        for (width, unsigned) in microsoft_literals() {
            let kind = types.kind(width, unsigned);
            let ty = integers.get(&kind);
            // Clang gives `i8` plain char and every other suffix a type of the named
            // signedness. Analysis relies on each type having the suffix's width.
            let signedness_matches = if (width, unsigned) == (MicrosoftIntegerWidth::Bits8, false) {
                kind == IntegerKind::Char
            } else {
                ty.is_some_and(|ty| ty.signed != unsigned)
            };
            if !signedness_matches || ty.is_none_or(|ty| ty.bits != width.bits()) {
                return Err(FrontendError::Environment(format!(
                    "Microsoft integer literal {} has type {kind:?}, which does not match its suffix",
                    microsoft_literal(width, unsigned)
                )));
            }
        }
    }
    Ok(VerifiedPredefines {
        macros: predefines,
        integers,
        size_type,
        ptrdiff_type,
        preferred_alignments,
        offsetof_supported,
        ascii_execution_charset: driver_ascii && library_ascii,
        microsoft_integer_types,
        floating_types,
        evaluation_method,
        function_pointer,
    })
}

/// Spell the zero literal that probes one Microsoft integer suffix, such as `0ui64`.
fn microsoft_literal(width: MicrosoftIntegerWidth, unsigned: bool) -> String {
    format!("0{}{}", if unsigned { "u" } else { "" }, width.spelling())
}

/// Every Microsoft integer suffix width and signedness that the frontend probes.
fn microsoft_literals() -> impl Iterator<Item = (MicrosoftIntegerWidth, bool)> {
    MicrosoftIntegerWidth::ALL.into_iter().flat_map(|width| [(width, false), (width, true)])
}

/// Collect the types libclang reported for the Microsoft literal probes that the compiler accepted.
fn microsoft_integer_types(
    observed: &BTreeMap<String, Option<IntegerKind>>,
) -> Result<MicrosoftIntegerTypes, FrontendError> {
    let kinds = |unsigned: bool| -> Result<[IntegerKind; 4], FrontendError> {
        let mut kinds = [IntegerKind::Int; 4];
        for (kind, width) in kinds.iter_mut().zip(MicrosoftIntegerWidth::ALL) {
            let literal = microsoft_literal(width, unsigned);
            *kind = observed.get(&literal).copied().flatten().ok_or_else(|| {
                FrontendError::Environment(format!(
                    "the compiler accepts the Microsoft integer literal {literal}, but libclang did not establish its type"
                ))
            })?;
        }
        Ok(kinds)
    };
    Ok(MicrosoftIntegerTypes { signed: kinds(false)?, unsigned: kinds(true)? })
}

/// Recognize a probe that failed only because the compiler rejects Microsoft integer suffixes.
fn only_invalid_suffix_errors(diagnostics: &str) -> bool {
    let mut found = false;
    for line in diagnostics.lines().filter(|line| line.contains("error:")) {
        if !line.contains("error: invalid suffix '") || !line.ends_with("' on integer constant") {
            return false;
        }
        found = true;
    }
    found
}

/// Allow an optional offsetof proof to fail only when diagnostics belong exclusively to that optional
/// witness.
fn only_offsetof_errors(diagnostics: &str) -> bool {
    let mut found = false;
    for line in diagnostics.lines().filter(|line| line.contains("error:")) {
        if !line.starts_with("pgrx_c_offsetof_proof:") || line.contains("fatal error:") {
            return false;
        }
        found = true;
    }
    found
}

/// Construct the character-set witness that makes supported character literal values independent of
/// host assumptions.
fn ascii_character_predicate() -> String {
    let mut terms = (32_u8..=126)
        .map(|byte| {
            let literal = match byte {
                b'\'' => "\\'".to_owned(),
                b'\\' => "\\\\".to_owned(),
                _ => char::from(byte).to_string(),
            };
            format!("('{literal}' == {byte})")
        })
        .collect::<Vec<_>>();
    for (escape, value) in
        [("a", 7), ("b", 8), ("f", 12), ("n", 10), ("r", 13), ("t", 9), ("v", 11)]
    {
        terms.push(format!("('\\{escape}' == {value})"));
    }
    terms.join(" && ")
}

/// Parse a verified numeric predefined macro for target representation checks.
fn macro_number(
    macros: &BTreeMap<&str, &MacroDefinition>,
    name: &str,
) -> Result<u64, FrontendError> {
    let mut name = name;
    let mut visited = BTreeSet::new();
    while visited.insert(name) {
        let definition = macros
            .get(name)
            .ok_or_else(|| FrontendError::Output(format!("missing compiler macro {name}")))?;
        let mut tokens =
            definition.tokens.iter().skip(1).filter(|token| token.kind != TokenKind::Comment);
        let token = tokens
            .next()
            .ok_or_else(|| FrontendError::Output(format!("empty compiler macro {name}")))?;
        if tokens.next().is_some() {
            return Err(FrontendError::Output(format!(
                "compiler macro {name} is not one numeric token"
            )));
        }
        if token.kind == TokenKind::Identifier {
            name = &token.spelling;
        } else {
            let digits = token.spelling.trim_end_matches(['u', 'U', 'l', 'L']);
            return digits.parse().map_err(|_| {
                FrontendError::Output(format!(
                    "compiler macro {name} has unsupported value {}",
                    token.spelling
                ))
            });
        }
    }
    Err(FrontendError::Output(format!("recursive compiler macro {name}")))
}

/// Assemble agreed scalar, pointer, character, and layout facts into the profile consumed by
/// analysis.
fn target_facts(
    verified: VerifiedPredefines,
    triple: String,
    pointer_width: usize,
    verbose: &str,
) -> Result<TargetFacts, FrontendError> {
    let VerifiedPredefines {
        macros: predefines,
        integers,
        size_type,
        ptrdiff_type,
        preferred_alignments,
        offsetof_supported,
        ascii_execution_charset,
        microsoft_integer_types,
        floating_types,
        evaluation_method,
        function_pointer,
    } = verified;
    let macros = predefines
        .iter()
        .map(|definition| (definition.name.as_str(), definition))
        .collect::<BTreeMap<_, _>>();
    let char_bits = u32::try_from(macro_number(&macros, "__CHAR_BIT__")?)
        .map_err(|_| FrontendError::Output("invalid CHAR_BIT".into()))?;
    let pointer_bits = macro_number(&macros, "__SIZEOF_POINTER__")?
        .checked_mul(u64::from(char_bits))
        .and_then(|bits| u32::try_from(bits).ok())
        .ok_or_else(|| FrontendError::Output("invalid pointer width".into()))?;
    if pointer_width != pointer_bits as usize {
        return Err(FrontendError::Environment(format!(
            "compiler pointer width {pointer_bits} differs from libclang width {pointer_width}"
        )));
    }
    for (name, kind) in [
        ("__SIZEOF_SHORT__", IntegerKind::Short),
        ("__SIZEOF_INT__", IntegerKind::Int),
        ("__SIZEOF_LONG__", IntegerKind::Long),
        ("__SIZEOF_LONG_LONG__", IntegerKind::LongLong),
    ] {
        let bits = macro_number(&macros, name)?
            .checked_mul(u64::from(char_bits))
            .ok_or_else(|| FrontendError::Output("invalid integer width".into()))?;
        if integers.get(&kind).is_none_or(|ty| u64::from(ty.bits) != bits) {
            return Err(FrontendError::Environment(format!(
                "compiler {name} differs from libclang type layout"
            )));
        }
    }
    for (name, kind) in [
        ("__SCHAR_MAX__", IntegerKind::SignedChar),
        ("__SHRT_MAX__", IntegerKind::Short),
        ("__INT_MAX__", IntegerKind::Int),
        ("__LONG_MAX__", IntegerKind::Long),
        ("__LONG_LONG_MAX__", IntegerKind::LongLong),
    ] {
        let bits = integers
            .get(&kind)
            .ok_or_else(|| {
                FrontendError::Output(format!("missing fundamental integer type {kind:?}"))
            })?
            .bits;
        let maximum = 1u64
            .checked_shl(
                bits.checked_sub(1)
                    .ok_or_else(|| FrontendError::Output("integer has no value bits".into()))?,
            )
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| {
                FrontendError::Environment(format!("unsupported integer precision for {kind:?}"))
            })?;
        if macro_number(&macros, name)? != maximum {
            return Err(FrontendError::Environment(format!(
                "{name} does not match the {bits}-bit integer representation; padding bits are unsupported"
            )));
        }
    }
    let byte_order = macro_number(&macros, "__BYTE_ORDER__")?;
    let byte_order = if byte_order == macro_number(&macros, "__ORDER_LITTLE_ENDIAN__")? {
        ByteOrder::Little
    } else if byte_order == macro_number(&macros, "__ORDER_BIG_ENDIAN__")? {
        ByteOrder::Big
    } else {
        return Err(FrontendError::Output("unsupported compiler byte order".into()));
    };
    let char_is_signed = integers
        .get(&IntegerKind::Char)
        .ok_or_else(|| FrontendError::Output("missing plain char type".into()))?
        .signed;
    if char_is_signed == macros.contains_key("__CHAR_UNSIGNED__") {
        return Err(FrontendError::Environment(
            "compiler plain-char signedness differs from libclang".into(),
        ));
    }
    let c_standard = if macros.contains_key("__STDC_VERSION__") {
        Some(macro_number(&macros, "__STDC_VERSION__")?)
    } else {
        None
    };
    let floating_point =
        floating_point_facts(&macros, floating_types, char_bits, evaluation_method, verbose)?;
    let arm_float_abi = if macros.contains_key("__ARM_EABI__") {
        if macro_number(&macros, "__ARM_EABI__")? != 1 || macro_number(&macros, "__ARM_PCS")? != 1 {
            return Err(FrontendError::Environment(
                "compiler did not establish the ARM EABI procedure-call convention".into(),
            ));
        }
        Some(if macros.contains_key("__ARM_PCS_VFP") {
            if macro_number(&macros, "__ARM_PCS_VFP")? != 1 {
                return Err(FrontendError::Environment(
                    "compiler reported an invalid ARM VFP procedure-call witness".into(),
                ));
            }
            crate::ArmFloatAbi::Vfp
        } else {
            crate::ArmFloatAbi::Base
        })
    } else {
        None
    };
    let ppc64_elf_abi = if macros.contains_key("_CALL_ELF") {
        Some(match macro_number(&macros, "_CALL_ELF")? {
            1 => crate::Ppc64ElfAbi::V1,
            2 => crate::Ppc64ElfAbi::V2,
            value => {
                return Err(FrontendError::Environment(format!(
                    "compiler reported an unknown PowerPC64 ELF procedure-call witness {value}"
                )));
            }
        })
    } else {
        None
    };
    Ok(TargetFacts {
        triple,
        pointer_bits,
        function_pointer,
        size_type,
        ptrdiff_type,
        preferred_alignments,
        arm_float_abi,
        ppc64_elf_abi,
        offsetof_supported,
        char_bits,
        char_is_signed,
        ascii_execution_charset,
        byte_order,
        c_standard,
        integers,
        microsoft_integer_types,
        floating_point,
    })
}

/// Reconcile floating representation with effective compiler options so lowering can reject altered
/// arithmetic semantics.
fn floating_point_facts(
    macros: &BTreeMap<&str, &MacroDefinition>,
    layouts: BTreeMap<FloatingKind, (u64, Option<u64>)>,
    char_bits: u32,
    evaluation_method: i32,
    verbose: &str,
) -> Result<FloatingPointFacts, FrontendError> {
    let radix = u32::try_from(macro_number(macros, "__FLT_RADIX__")?)
        .map_err(|_| FrontendError::Output("invalid floating-point radix".into()))?;
    let mut types = BTreeMap::new();
    for (kind, prefix, sizeof) in [
        (FloatingKind::Float, "__FLT", "__SIZEOF_FLOAT__"),
        (FloatingKind::Double, "__DBL", "__SIZEOF_DOUBLE__"),
        (FloatingKind::LongDouble, "__LDBL", "__SIZEOF_LONG_DOUBLE__"),
    ] {
        let Some(&(size, alignment)) = layouts.get(&kind) else { continue };
        if macro_number(macros, sizeof)? != size {
            return Err(FrontendError::Environment(format!(
                "compiler {sizeof} differs from libclang type layout"
            )));
        }
        let storage_bits = size
            .checked_mul(u64::from(char_bits))
            .and_then(|bits| u32::try_from(bits).ok())
            .ok_or_else(|| FrontendError::Output("invalid floating-point width".into()))?;
        let mantissa_digits = u32::try_from(macro_number(macros, &format!("{prefix}_MANT_DIG__"))?)
            .map_err(|_| FrontendError::Output("invalid floating-point precision".into()))?;
        types.insert(
            kind,
            FloatingType {
                storage_bits,
                alignment,
                radix,
                mantissa_digits,
                min_exponent: macro_signed_number(macros, &format!("{prefix}_MIN_EXP__"))?,
                max_exponent: macro_signed_number(macros, &format!("{prefix}_MAX_EXP__"))?,
                has_subnormals: macro_number(macros, &format!("{prefix}_HAS_DENORM__"))? == 1,
                has_infinity: macro_number(macros, &format!("{prefix}_HAS_INFINITY__"))? == 1,
                has_quiet_nan: macro_number(macros, &format!("{prefix}_HAS_QUIET_NAN__"))? == 1,
            },
        );
    }
    let effective_options = frontend_arguments(verbose)?
        .into_iter()
        .filter(|option| {
            option.starts_with("-ffp-")
                || option.starts_with("-fexcess-precision=")
                || option.starts_with("-fdenormal-fp-math")
                || matches!(
                    option.as_str(),
                    "-frounding-math"
                        | "-fno-rounding-math"
                        | "-ffast-math"
                        | "-ffinite-math-only"
                        | "-funsafe-math-optimizations"
                        | "-fno-signed-zeros"
                        | "-freciprocal-math"
                        | "-fapprox-func"
                        | "-menable-no-nans"
                        | "-menable-no-infs"
                        | "-menable-unsafe-fp-math"
                        | "-fno-strict-float-cast-overflow"
                )
        })
        .collect::<Vec<_>>();
    let unsupported_options = effective_options
        .iter()
        .filter(|option| {
            !matches!(
                option.as_str(),
                "-ffp-contract=off"
                    | "-fno-rounding-math"
                    | "-ffp-exception-behavior=ignore"
                    | "-ffp-eval-method=source"
                    | "-fexcess-precision=standard"
                    | "-fdenormal-fp-math=ieee"
                    | "-fdenormal-fp-math=ieee,ieee"
                    | "-fdenormal-fp-math-f32=ieee"
                    | "-fdenormal-fp-math-f32=ieee,ieee"
            )
        })
        .cloned()
        .collect();
    Ok(FloatingPointFacts {
        types,
        evaluation_method: Some(evaluation_method),
        fast_math: macros.contains_key("__FAST_MATH__"),
        finite_math_only: macro_number(macros, "__FINITE_MATH_ONLY__")? != 0,
        effective_options,
        unsupported_options,
    })
}

/// Read a signed predefined numeric fact without losing the negative exponent or evaluation value.
fn macro_signed_number(
    macros: &BTreeMap<&str, &MacroDefinition>,
    name: &str,
) -> Result<i32, FrontendError> {
    let definition = macros
        .get(name)
        .ok_or_else(|| FrontendError::Output(format!("missing compiler macro {name}")))?;
    let tokens = definition
        .tokens
        .iter()
        .skip(1)
        .filter(|token| token.kind != TokenKind::Comment)
        .map(|token| token.spelling.as_str())
        .collect::<Vec<_>>();
    let tokens = match tokens.as_slice() {
        ["(", rest @ .., ")"] => rest,
        tokens => tokens,
    };
    let (negative, digits) = match tokens {
        [digits] => (false, *digits),
        ["-", digits] => (true, *digits),
        _ => {
            return Err(FrontendError::Output(format!(
                "compiler macro {name} is not a signed integer"
            )));
        }
    };
    let value = digits.trim_end_matches(['u', 'U', 'l', 'L']).parse::<i32>().map_err(|_| {
        FrontendError::Output(format!("compiler macro {name} has an invalid exponent"))
    })?;
    Ok(if negative { -value } else { value })
}

/// Extract the effective cc1 command from verbose output for semantic option auditing.
fn frontend_arguments(verbose: &str) -> Result<Vec<String>, FrontendError> {
    verbose
        .lines()
        .filter_map(shlex::split)
        .find(|arguments| arguments.iter().any(|argument| argument == "-cc1"))
        .ok_or_else(|| FrontendError::Output("missing effective Clang frontend arguments".into()))
}

/// Determine signed-overflow policy and unsupported semantic modes from recorded and effective
/// compiler options.
fn semantic_options(
    arguments: &[String],
    verbose: &str,
) -> Result<(SignedOverflow, Vec<String>), FrontendError> {
    let frontend = frontend_arguments(verbose)?;
    // The driver resolves option overrides. Clang's trap mode takes precedence over
    // wrapping; interpreting GCC's ordering rules here would produce a different policy.
    let overflow = if frontend.iter().any(|argument| argument == "-ftrapv") {
        SignedOverflow::Trapping
    } else if frontend.iter().any(|argument| argument == "-fwrapv") {
        SignedOverflow::Wrapping
    } else {
        SignedOverflow::Undefined
    };
    let mut unsupported = Vec::new();
    for argument in arguments {
        if argument.starts_with("-f")
            && !is_floating_point_option(argument)
            && !is_packaging_codegen_option(argument)
            && !matches!(
                argument.as_str(),
                "-fwrapv"
                    | "-fno-wrapv"
                    | "-ftrapv"
                    | "-fno-trapv"
                    | "-fstrict-overflow"
                    | "-fno-strict-overflow"
                    | "-fno-strict-aliasing"
                    | "-fstrict-aliasing"
                    | "-fPIC"
                    | "-fpic"
                    | "-fPIE"
                    | "-fpie"
                    | "-fno-omit-frame-pointer"
                    | "-fomit-frame-pointer"
                    | "-fno-common"
                    | "-fcommon"
                    | "-ffunction-sections"
                    | "-fno-function-sections"
                    | "-fdata-sections"
                    | "-fno-inline"
                    | "-finline-functions"
                    | "-finline-hint-functions"
                    | "-fbuiltin"
                    | "-fno-builtin"
                    // Explicit runtime markers are lowered before PostgreSQL
                    // inspection. Other callers may use a newer driver directly.
                    | "-fms-runtime-lib=dll"
                    | "-fms-runtime-lib=dll_dbg"
                    | "-fms-runtime-lib=static"
                    | "-fms-runtime-lib=static_dbg"
                    // The closed forwarded CL /MT option concerns C++ standard
                    // library LTO visibility; this pipeline only admits C.
                    | "-flto-visibility-public-std"
                    // Writable string literals remain refused: CArray assumes
                    // string-literal storage cannot legally be mutated.
                    | "-fno-writable-strings"
                    | "-fno-asynchronous-unwind-tables"
                    | "-fasynchronous-unwind-tables"
                    | "-fno-unwind-tables"
                    | "-funwind-tables"
                    | "-fstack-protector"
                    | "-fstack-protector-strong"
                    | "-fstack-protector-all"
                    | "-fno-stack-protector"
                    // These add stack-page/control-flow instrumentation without
                    // changing C values, types or access qualification. Keep
                    // their original arguments for native helper compilation.
                    | "-fstack-clash-protection"
                    | "-fno-stack-clash-protection"
                    | "-fcf-protection"
                    | "-fcf-protection=full"
                    | "-fcf-protection=branch"
                    | "-fcf-protection=return"
                    | "-fcf-protection=none"
                    // LTO controls optimization and object representation, not
                    // C expression types or values. Native support still needs
                    // ordinary object code for the Rust linker's toolchain.
                    | "-flto"
                    | "-flto=full"
                    | "-flto=thin"
                    | "-flto=auto"
                    | "-flto=jobserver"
                    | "-fno-lto"
                    | "-ffat-lto-objects"
                    | "-fno-fat-lto-objects"
                    | "-funsigned-char"
                    | "-fsigned-char"
                    // Every enum's compatible integer, size and alignment is
                    // obtained from the compiler and reconciled with bindgen.
                    | "-fshort-enums"
                    | "-fno-short-enums"
                    // Packaging flags change instrumentation, linkage codegen or
                    // unwind metadata. Original preprocessing still establishes
                    // their feature macros and file-mapping effects.
                    | "-fexceptions"
                    | "-fno-exceptions"
                    | "-fplt"
                    | "-fno-plt"
                    | "-fsemantic-interposition"
                    | "-fno-semantic-interposition"
                    | "-fprofile-arcs"
                    | "-fno-profile-arcs"
                    | "-ftest-coverage"
                    | "-fno-test-coverage"
            )
            || argument == "-Ofast"
            // Explicit alternate ABIs can change native function register/stack
            // contracts even when all scalar layouts remain identical. ARM's
            // float ABI is modeled separately through protected PCS witnesses.
            || argument.starts_with("-mabi=")
            || argument.starts_with("-mregparm=")
            || argument == "-mrtd"
        {
            unsupported.push(argument.clone());
        }
    }
    Ok((overflow, unsupported))
}

/// Recognize only reviewed path mapping, random seed, and register-clear modes; unrecognized `-f`
/// options still reject the profile so a new ABI or language mode cannot silently enter Rust lowering.
fn is_packaging_codegen_option(argument: &str) -> bool {
    ["-ffile-prefix-map=", "-fdebug-prefix-map=", "-fmacro-prefix-map="]
        .into_iter()
        .any(|prefix| argument.strip_prefix(prefix).is_some_and(|mapping| mapping.contains('=')))
        || argument.strip_prefix("-frandom-seed=").is_some_and(|seed| !seed.is_empty())
        || matches!(
            argument,
            "-fzero-call-used-regs=skip"
                | "-fzero-call-used-regs=used-gpr"
                | "-fzero-call-used-regs=all-gpr"
                | "-fzero-call-used-regs=used"
                | "-fzero-call-used-regs=all"
                | "-fms-runtime-lib=dll"
                | "-fms-runtime-lib=dll_dbg"
                | "-fms-runtime-lib=static"
                | "-fms-runtime-lib=static_dbg"
        )
}

/// Identify flags that can alter floating arithmetic and therefore require explicit profile
/// reasoning.
fn is_floating_point_option(argument: &str) -> bool {
    argument.starts_with("-ffp-")
        || argument.starts_with("-fdenormal-fp-math")
        || argument.starts_with("-fexcess-precision=")
        || matches!(
            argument,
            "-ffast-math"
                | "-fno-fast-math"
                | "-ffinite-math-only"
                | "-fno-finite-math-only"
                | "-frounding-math"
                | "-fno-rounding-math"
                | "-funsafe-math-optimizations"
                | "-fno-unsafe-math-optimizations"
                | "-fassociative-math"
                | "-fno-associative-math"
                | "-freciprocal-math"
                | "-fno-reciprocal-math"
                | "-fsigned-zeros"
                | "-fno-signed-zeros"
                | "-fhonor-nans"
                | "-fno-honor-nans"
                | "-fhonor-infinities"
                | "-fno-honor-infinities"
                | "-fapprox-func"
                | "-fno-approx-func"
                | "-ftrapping-math"
                | "-fno-trapping-math"
                | "-fstrict-float-cast-overflow"
                | "-fno-strict-float-cast-overflow"
        )
}

/// Decode Clang's dependency filename quoting for later input tracking.
///
/// Clang emits native Windows separators without escaping ordinary backslashes. It
/// doubles dollars, escapes hashes, and doubles preceding backslashes only when
/// escaping a space. Decode that format instead of treating every backslash as a
/// shell escape; otherwise valid header paths lose their directory separators.
pub(crate) fn parse_dependencies(output: &str) -> Result<BTreeSet<PathBuf>, FrontendError> {
    let (_, paths) = output
        .split_once(':')
        .ok_or_else(|| FrontendError::Output("missing Clang dependency target".into()))?;
    let mut files = BTreeSet::new();
    let mut word = String::new();
    let mut characters = paths.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                let mut backslashes = 1;
                while characters.peek() == Some(&'\\') {
                    characters.next();
                    backslashes += 1;
                }
                match characters.peek().copied() {
                    Some(' ') if backslashes % 2 == 1 => {
                        word.extend(std::iter::repeat_n('\\', backslashes / 2));
                        word.push(' ');
                        characters.next();
                    }
                    Some('#') => {
                        word.extend(std::iter::repeat_n('\\', backslashes - 1));
                        word.push('#');
                        characters.next();
                    }
                    Some('\n') if backslashes == 1 && word.is_empty() => {
                        characters.next();
                    }
                    Some('\r') if backslashes == 1 && word.is_empty() => {
                        characters.next();
                        if characters.next() != Some('\n') {
                            return Err(FrontendError::Output(
                                "unfinished dependency line continuation".into(),
                            ));
                        }
                    }
                    Some(_) => word.extend(std::iter::repeat_n('\\', backslashes)),
                    None => {
                        return Err(FrontendError::Output("unfinished dependency escape".into()));
                    }
                }
            }
            '$' if characters.peek() == Some(&'$') => {
                characters.next();
                word.push('$');
            }
            character if character.is_whitespace() => {
                if !word.is_empty() {
                    files.insert(input_path(Path::new(&word))?);
                    word.clear();
                }
            }
            character => word.push(character),
        }
    }
    if !word.is_empty() {
        files.insert(input_path(Path::new(&word))?);
    }
    Ok(files)
}

/// Record files, fingerprints, search roots, and environment values that can change compiler
/// observations.
fn build_inputs(
    arguments: &[String],
    verbose: &str,
    mut files: BTreeSet<PathBuf>,
    compiler_search: &CompilerSearch,
) -> Result<BuildInputs, FrontendError> {
    // Successful header-availability searches appear in dependency output even
    // when the header is never included. Track both its lookup spelling and
    // canonical identity, just as we do for actual inclusions.
    let identities = files.iter().map(|path| absolute_path(path)).collect::<Result<Vec<_>, _>>()?;
    files.extend(identities);
    let mut directories = BTreeSet::new();
    // Quoted includes search their including file's directory before -I directories.
    for path in &files {
        if let Some(parent) = path.parent() {
            directories.insert(parent.to_owned());
        }
    }
    let mut searching = false;
    for line in verbose.lines() {
        if line.contains("search starts here:") {
            searching = true;
            continue;
        }
        if line.trim() == "End of search list." {
            searching = false;
            continue;
        }
        if searching {
            let path = line.trim().trim_end_matches(" (framework directory)");
            directories.insert(absolute_path(Path::new(path))?);
        }
    }
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let directory = if argument == "-Xclang" {
            if arguments.next().is_some_and(|option| option == "-c-isystem") {
                Some(forwarded_c_include(&mut arguments)?)
            } else {
                None
            }
        } else if argument == "-cxx-isystem" {
            // This path is an operand, but it does not affect the inspected C search.
            let _operand = arguments.next();
            None
        } else if matches!(
            argument.as_str(),
            "-I" | "-isystem"
                | "-iquote"
                | "-idirafter"
                | "-F"
                | "-iframework"
                | "-isysroot"
                | "--sysroot"
                | "-resource-dir"
        ) {
            arguments.next().map(String::as_str)
        } else {
            [
                "-isystem",
                "-iquote",
                "-idirafter",
                "-iframework",
                "-I",
                "-F",
                "--sysroot=",
                "-resource-dir=",
            ]
            .into_iter()
            .find_map(|prefix| argument.strip_prefix(prefix).filter(|value| !value.is_empty()))
        };
        if let Some(directory) = directory {
            let path = Path::new(directory);
            let path = if path.is_absolute() {
                path.to_owned()
            } else {
                std::env::current_dir()
                    .map_err(|source| FrontendError::FileIo { path: path.into(), source })?
                    .join(path)
            };
            // Keep absent search roots: creating them can change include resolution.
            if let Ok(identity) = path.canonicalize() {
                directories.insert(identity);
            }
            directories.insert(path);
        }
    }
    files.extend(compiler_search.files.iter().cloned());
    directories.extend(compiler_search.required_directories.iter().cloned());
    let environment = [
        "PATH",
        "CLANG_PATH",
        "CLANG_NO_DEFAULT_CONFIG",
        "LIBCLANG_PATH",
        "LLVM_CONFIG_PATH",
        "SDKROOT",
        "MACOSX_DEPLOYMENT_TARGET",
        "CPATH",
        "C_INCLUDE_PATH",
        "CPLUS_INCLUDE_PATH",
        "INCLUDE",
    ]
    .into_iter()
    .filter(|name| *name != "PATH" || compiler_search.searched_path)
    .map(|name| {
        let value = match std::env::var(name) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(FrontendError::Environment(format!(
                    "{name} is not UTF-8 and cannot be recorded"
                )));
            }
        };
        Ok((name.into(), value))
    })
    .collect::<Result<_, _>>()?;
    let file_identities = fingerprints::file_identities(files.iter())?;
    let fingerprints = fingerprint_files(files.iter())?;
    if fingerprints::file_identities(files.iter())? != file_identities {
        return Err(FrontendError::Environment(
            "an input target changed while recording fingerprints".into(),
        ));
    }
    Ok(BuildInputs {
        current_directory: std::env::current_dir().map_err(|error| {
            FrontendError::Environment(format!("could not record working directory: {error}"))
        })?,
        files: files.into_iter().collect(),
        fingerprints,
        file_identities,
        directories: directories.into_iter().collect(),
        executable_search_directories: Vec::new(),
        environment,
    })
}

/// Reject file-content changes after inspection before later phases combine stale and fresh facts.
pub(crate) fn verify_input_files(inputs: &BuildInputs) -> Result<(), FrontendError> {
    let identities = fingerprints::file_identities(inputs.file_identities.keys())?;
    if let Some((path, _)) = identities
        .iter()
        .find(|(path, identity)| inputs.file_identities.get(*path) != Some(*identity))
    {
        return Err(FrontendError::Environment(format!(
            "{} target changed after inspection",
            path.display()
        )));
    }
    let actual = fingerprint_files(inputs.fingerprints.keys())?;
    if fingerprints::file_identities(inputs.file_identities.keys())? != identities {
        return Err(FrontendError::Environment(
            "an input target changed while verifying fingerprints".into(),
        ));
    }
    if let Some((path, _)) =
        actual.iter().find(|(path, digest)| inputs.fingerprints.get(*path) != Some(*digest))
    {
        return Err(FrontendError::Environment(format!(
            "{} changed after inspection",
            path.display()
        )));
    }
    Ok(())
}

// Read stdout and stderr concurrently so either pipe can fill without blocking Clang.
// The channel also lets an output limit stop the child before it exits.
/// Run a driver phase with bounded concurrent output capture so either pipe cannot deadlock the
/// other.
pub(crate) fn run_compiler(
    compiler: &Path,
    arguments: &[String],
) -> Result<CompilerOutput, FrontendError> {
    run_compiler_with_input(compiler, arguments, None, None)
}

/// Compile and archive generated access primitives under the inspected C flags.
/// The source must include the same inspected header; callers retain the source
/// and archive alongside their other generated bindings. Both tools have the
/// frontend's bounded diagnostics, and failed children are reaped.
/// Fresh staged outputs are checked before publication; publication errors can
/// leave the object updated without replacing the archive.
/// Preprocess with the original flags before compiling the fixed token stream
/// as target-native machine code. This preserves header branches that
/// depend on PIC/PIE predefines even when native backend flags differ from the
/// inspected mode, and prevents forced includes from running a second time.
/// Backend output flags keep the archive independent of Clang's LLVM version
/// and allow the linker to discard unused PostgreSQL entry points.
pub fn compile_native_support(
    profile: &CompilationProfile,
    source: &Path,
    object: &Path,
    archive: &Path,
) -> Result<(), FrontendError> {
    validate_arguments(&profile.arguments)?;
    let path = |path: &Path| {
        path.to_str().map(str::to_owned).ok_or_else(|| {
            FrontendError::Output(format!("native support path is not UTF-8: {}", path.display()))
        })
    };
    let source_identity = std::fs::canonicalize(source)
        .map_err(|error| FrontendError::NativeIo { path: source.into(), source: error })?;
    let object_identity = native_output_identity(object)?;
    let archive_identity = native_output_identity(archive)?;
    if source_identity == object_identity
        || source_identity == archive_identity
        || object_identity == archive_identity
    {
        return Err(FrontendError::Arguments(
            "native source, object and archive must have distinct paths".into(),
        ));
    }
    let stage = |destination: &Path| {
        let parent = destination.parent().ok_or_else(|| {
            FrontendError::Arguments(format!(
                "native output has no parent directory: {}",
                destination.display()
            ))
        })?;
        tempfile::Builder::new()
            .prefix(".pgrx-native-")
            .tempdir_in(parent)
            .map_err(|source| FrontendError::NativeIo { path: parent.into(), source })
    };
    let object_stage = stage(&object_identity)?;
    let archive_stage = stage(&archive_identity)?;
    let staged_object = object_stage
        .path()
        .join(object.file_name().expect("native output identity validated its filename"));
    let msvc = profile.target.uses_msvc_abi();
    let staged_archive = archive_stage.path().join(if msvc { "support.lib" } else { "support.a" });
    // Keep the input beside the fixed archive name, separate from the object
    // staging directory whose filename is chosen by the caller.
    let staged_source = archive_stage.path().join("support.i");
    let mut preprocessing = profile.arguments.clone();
    preprocessing.extend(["-x".into(), "c".into(), "-E".into(), path(source)?]);
    let expanded = run_compiler(&profile.compiler.executable, &preprocessing)?;
    std::fs::write(&staged_source, expanded.stdout)
        .map_err(|source| FrontendError::NativeIo { path: staged_source.clone(), source })?;
    let args = native_object_arguments(profile, &staged_source, &staged_object)?;
    run_compiler(&profile.compiler.executable, &args)?;
    require_native_artifact(&staged_object, "object")?;
    let (archiver, archive_arguments) = native_archive_command(
        &profile.compiler.executable,
        crate::model::is_windows_triple(&profile.target.triple),
        &staged_object,
        &staged_archive,
    )?;
    run_compiler(&archiver, &archive_arguments)?;
    require_native_artifact(&staged_archive, "archive")?;
    std::fs::rename(&staged_object, object)
        .map_err(|source| FrontendError::NativeIo { path: object.into(), source })?;
    std::fs::rename(&staged_archive, archive)
        .map_err(|source| FrontendError::NativeIo { path: archive.into(), source })?;
    Ok(())
}

/// Preserve inspected preprocessing while selecting regular native code for the target ABI.
fn native_object_arguments(
    profile: &CompilationProfile,
    source: &Path,
    object: &Path,
) -> Result<Vec<String>, FrontendError> {
    let mut args = profile.arguments.clone();
    args.extend([
        "-x".into(),
        "cpp-output".into(),
        // Preprocessor-only flags already took effect. Clang ignores them for
        // cpp-output; suppress its unused-argument diagnostic even with -Werror.
        "-Qunused-arguments".into(),
        "-c".into(),
        "-fno-lto".into(),
        // Coverage is an observation facility, not an expression semantic.
        // PostgreSQL's coverage runtime is not linked into Rust extensions.
        "-fno-profile-arcs".into(),
        "-fno-test-coverage".into(),
        // Generated native helpers belong to this extension's inspected
        // profile. ELF interposition must not substitute another extension's
        // layouts or access routines; preprocessing has already frozen C input.
        "-fvisibility=hidden".into(),
        "-ffunction-sections".into(),
        "-fdata-sections".into(),
        path_string(source)?.to_owned(),
        "-o".into(),
        path_string(object)?.to_owned(),
    ]);
    // Every Windows target uses COFF, including MinGW and versioned MSVC triples.
    if !crate::model::is_windows_triple(&profile.target.triple) {
        args.push("-fPIC".into());
    }
    // MSVC's deprecated POSIX names (for example mkdir) resolve through oldnames.
    // Clang's GNU driver omits this default when no CRT mode was recorded; add
    // only the compatibility library after preprocessing, without choosing a
    // CRT or changing its predefines. Explicit CRT lowering already adds it.
    if profile.target.uses_msvc_abi()
        && !args.windows(2).any(|pair| pair == ["-Xclang", "--dependent-lib=oldnames"])
    {
        args.extend(["-Xclang".into(), "--dependent-lib=oldnames".into()]);
    }
    Ok(args)
}

/// Prefer the selected Clang's LLVM archive tools and preserve the target's COFF format on every
/// Windows ABI. Without an adjacent Windows librarian, LLVM-ar's explicit COFF mode remains
/// available; Unix archives may use the system ar when no LLVM archiver is found.
fn native_archive_command(
    compiler: &Path,
    windows_target: bool,
    object: &Path,
    archive: &Path,
) -> Result<(PathBuf, Vec<String>), FrontendError> {
    let librarian = compiler.with_file_name(format!("llvm-lib{}", std::env::consts::EXE_SUFFIX));
    let archiver = if windows_target && librarian.is_file() {
        librarian
    } else if let Some(archiver) = llvm_archiver(compiler) {
        archiver
    } else if windows_target {
        PathBuf::from(format!("llvm-ar{}", std::env::consts::EXE_SUFFIX))
    } else {
        PathBuf::from("ar")
    };
    let arguments = if windows_target && archiver.file_stem().is_some_and(|name| name == "llvm-lib")
    {
        vec![format!("/OUT:{}", path_string(archive)?), path_string(object)?.to_owned()]
    } else {
        let mut args =
            vec!["crs".into(), path_string(archive)?.to_owned(), path_string(object)?.to_owned()];
        if windows_target {
            args.insert(0, "--format=coff".into());
        }
        args
    };
    Ok((archiver, arguments))
}

/// Find the llvm-ar of the selected Clang's LLVM release: as `llvm-ar-<major>` beside a
/// `clang-<major>` driver, then beside the driver, then beside the driver's resolved path.
/// Debian installs `/usr/bin/clang-14` and `/usr/bin/llvm-ar-14` as links into
/// `/usr/lib/llvm-14/bin`, which holds the unversioned names, while `/usr/bin/llvm-ar` belongs
/// to the distribution's default LLVM release.
fn llvm_archiver(compiler: &Path) -> Option<PathBuf> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let adjacent = compiler.with_file_name(format!("llvm-ar{suffix}"));
    let versioned = compiler
        .file_stem()
        .and_then(|stem| stem.to_str()?.strip_prefix("clang-"))
        .filter(|major| !major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|major| compiler.with_file_name(format!("llvm-ar-{major}{suffix}")));
    let resolved = compiler
        .canonicalize()
        .ok()
        .map(|compiler| compiler.with_file_name(format!("llvm-ar{suffix}")));
    [versioned, Some(adjacent), resolved].into_iter().flatten().find(|archiver| archiver.is_file())
}

/// Resolve output identities, including absent filenames, to reject source/object/archive aliasing.
fn native_output_identity(path: &Path) -> Result<PathBuf, FrontendError> {
    let name = path.file_name().ok_or_else(|| {
        FrontendError::Arguments(format!("native output has no filename: {}", path.display()))
    })?;
    std::fs::canonicalize(path)
        .or_else(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
            let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
            std::fs::canonicalize(parent.unwrap_or_else(|| Path::new(".")))
                .map(|parent| parent.join(name))
        })
        .map_err(|source| FrontendError::NativeIo { path: path.into(), source })
}

/// Require a fresh nonempty regular output before native generation accepts a tool invocation as
/// successful.
fn require_native_artifact(path: &Path, kind: &str) -> Result<(), FrontendError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        FrontendError::Output(format!("native tool did not produce its {kind}: {error}"))
    })?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(FrontendError::Output(format!(
            "native tool did not produce a nonempty regular {kind}"
        )));
    }
    Ok(())
}

/// Feed an optional owned probe while bounding pipes and an optional witness file.
/// The owner keeps the witness alive through the call; a growing file above the
/// shared output budget stops and reaps the child like an overflowing pipe. No time limit
/// applies, so a compiler slowed by a loaded machine yields the same bindings as on an idle one.
/// A child ended by a signal is [`FrontendError::CompilerTerminated`], never `CompilerFailed`, so
/// an out-of-memory kill cannot pass for a probe the compiler rejected.
fn run_compiler_with_input(
    compiler: &Path,
    arguments: &[String],
    source: Option<String>,
    witness: Option<&Path>,
) -> Result<CompilerOutput, FrontendError> {
    let failure = |source| FrontendError::CompilerIo { compiler: compiler.into(), source };
    let mut child = RunningCompiler(
        Command::new(compiler)
            .args(arguments)
            .env("LC_ALL", "C")
            // Driver-only edits bypass libclang and the recorded argument profile.
            .env_remove("CCC_OVERRIDE_OPTIONS")
            .env_remove("CL")
            .env_remove("_CL_")
            .env_remove("CLANG_SPAWN_CC1")
            .env_remove("CLANG_NO_INTEGRATED_CC1")
            .stdin(if source.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failure)?,
    );
    if let Some(source) = source {
        let mut stdin = child.0.stdin.take().expect("piped stdin is present after spawning");
        // The writer owns its bounded probe and pipe. Killing/reaping the compiler on an
        // error also closes the reader; no borrowing crosses this thread.
        thread::Builder::new()
            .name("pgrx-c-macros-stdin".into())
            .spawn(move || {
                let _ = stdin.write_all(source.as_bytes());
            })
            .map_err(failure)?;
    }
    let stdout = child.0.stdout.take().expect("piped stdout is present after spawning");
    let stderr = child.0.stderr.take().expect("piped stderr is present after spawning");
    let (sender, receiver) = mpsc::channel();
    start_reader(stdout, true, sender.clone()).map_err(failure)?;
    start_reader(stderr, false, sender.clone()).map_err(failure)?;
    drop(sender);
    let mut stdout = None;
    let mut stderr = None;
    let mut status = None;
    'result: loop {
        if let Some(witness) = witness {
            match std::fs::metadata(witness) {
                Ok(metadata) if metadata.len() > OUTPUT_LIMIT => {
                    break Err(FrontendError::OutputLimit(compiler.into()));
                }
                Ok(_) => {}
                Err(source) => break Err(FrontendError::FileIo { path: witness.into(), source }),
            }
        }
        while let Ok((is_stdout, result)) = receiver.try_recv() {
            let bytes = match result {
                Ok(bytes) => bytes,
                Err(error) => break 'result Err(failure(error)),
            };
            if bytes.len() as u64 > OUTPUT_LIMIT {
                break 'result Err(FrontendError::OutputLimit(compiler.into()));
            }
            let text = String::from_utf8(bytes).map_err(|error| {
                FrontendError::Output(format!(
                    "{} emitted non-UTF-8 output: {error}",
                    compiler.display()
                ))
            });
            match text {
                Ok(text) if is_stdout => stdout = Some(text),
                Ok(text) => stderr = Some(text),
                Err(error) => break 'result Err(error),
            }
        }
        if status.is_none() {
            match child.0.try_wait() {
                Ok(exit) => status = exit,
                Err(error) => break Err(failure(error)),
            }
        }
        if let (Some(status), true, true) = (status, stdout.is_some(), stderr.is_some()) {
            let stdout = stdout.take().expect("the completed stdout reader supplied its result");
            let stderr = stderr.take().expect("the completed stderr reader supplied its result");
            break if status.success() {
                Ok(CompilerOutput { stdout, stderr })
            } else if status.code().is_none() {
                // Only a Unix signal ends a process without an exit code.
                Err(FrontendError::CompilerTerminated {
                    compiler: compiler.into(),
                    status,
                    diagnostics: stderr,
                })
            } else {
                Err(FrontendError::CompilerFailed {
                    compiler: compiler.into(),
                    status,
                    diagnostics: stderr,
                })
            };
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Own a child process so early returns and diagnostic failures still kill and reap it.
struct RunningCompiler(
    /// The child process owned until completion or explicit kill/reap on failure.
    Child,
);

/// Release resources owned by RunningCompiler even when a compiler or proof phase exits early.
impl Drop for RunningCompiler {
    /// Kill and reap a still-running compiler so errors do not leave owned child processes
    /// behind.
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Drain one compiler pipe on an owned thread with a byte budget and report its result to the
/// coordinator.
fn start_reader(
    stream: impl Read + Send + 'static,
    is_stdout: bool,
    sender: mpsc::Sender<(bool, io::Result<Vec<u8>>)>,
) -> io::Result<()> {
    thread::Builder::new()
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = stream.take(OUTPUT_LIMIT + 1).read_to_end(&mut bytes).map(|_| bytes);
            let _ = sender.send((is_stdout, result));
        })
        .map(|_| ())
}

/// Extract the Clang release major used to require a driver compatible with the loaded library.
pub(crate) fn version_major(version: &str) -> Option<u32> {
    let (_, version) = version.split_once("clang version ")?;
    version.split('.').next()?.parse().ok()
}

/// Reject automatically loaded driver configuration whose unrecorded flags would defeat reproducible
/// analysis.
///
/// Clang 16 and later load default configuration files: `<triple>-<driver>.cfg` or, without one,
/// `<triple>.cfg` together with a driver-mode file such as `clang.cfg`, which applies to every
/// target. Some distributions install them; Gentoo, for example, installs `clang.cfg`.
/// `CLANG_NO_DEFAULT_CONFIG=1` or `--no-default-config` turns them off for the driver and
/// libclang alike, so the refusal names both.
pub(crate) fn validate_driver_configuration(verbose: &str) -> Result<(), FrontendError> {
    if let Some(configuration) =
        verbose.lines().find(|line| line.trim_start().starts_with("Configuration file:"))
    {
        return Err(FrontendError::Environment(format!(
            "automatic Clang configuration is unsupported for reproducible analysis: {}; \
             set CLANG_NO_DEFAULT_CONFIG=1 or pass --no-default-config to analyze without \
             default configuration files",
            configuration.trim()
        )));
    }
    Ok(())
}

/// Normalize protected option operands first, then fold CRT selectors across the complete argv.
/// Explicit target options override the native target environment; other option operands cannot
/// masquerade as a target or runtime selector. Compiler witnesses establish the final ABI later.
/// An MSVC target also keeps incompatible pointer types a warning, as its own compiler does.
pub(crate) fn prepare_arguments(arguments: &[String]) -> Result<Vec<String>, FrontendError> {
    let normalized = normalize_arguments(arguments)?;
    let msvc = crate::model::targets_msvc(explicit_target(&normalized));
    let mut prepared = crate::lower_msvc_runtime_flags(&normalized, msvc)?;
    if msvc && !prepared.iter().any(|argument| argument == MSVC_POINTER_TYPE_WARNING) {
        // First, so an explicit warning option later in the profile still decides.
        prepared.insert(0, MSVC_POINTER_TYPE_WARNING.into());
    }
    Ok(prepared)
}

/// Find the last explicit target without treating another option's operand as a selector.
pub(crate) fn explicit_target(arguments: &[String]) -> Option<&str> {
    let mut target = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if matches!(argument.as_str(), "-target" | "--target") {
            if let Some(triple) = arguments.next() {
                target = Some(triple.as_str());
            }
        } else if VALUE_OPTIONS.contains(&argument.as_str())
            || matches!(
                argument.as_str(),
                "-x" | "-Xclang" | "-Xpreprocessor" | "-mllvm" | "/I" | "/D" | "/U" | "/FI"
            )
        {
            let _operand = arguments.next();
        } else if let Some(triple) =
            argument.strip_prefix("--target=").or_else(|| argument.strip_prefix("-target="))
        {
            target = Some(triple);
        }
    }
    target
}

/// Keeps an incompatible pointer type a warning for an MSVC target, as Microsoft's C compiler
/// reports it (C4133). PostgreSQL's MSVC atomics depend on that: `generic-msvc.h` passes
/// `volatile uint32 *` where the `Interlocked*` functions take `volatile long *`. Clang 22
/// reports it as an error unless told otherwise, which refuses every PostgreSQL header set.
pub const MSVC_POINTER_TYPE_WARNING: &str = "-Wno-error=incompatible-pointer-types";

/// Normalize the narrowly supported preprocessor forwarding forms used by packaged PostgreSQL.
/// Raw CL switches on a Windows profile use the reviewed recorded-flag translation. Every forwarded
/// definition still passes the protected target-fact checks; other preprocessor actions remain
/// refused rather than silently changing the inspected inputs.
fn normalize_arguments(arguments: &[String]) -> Result<Vec<String>, FrontendError> {
    let mut normalized = Vec::with_capacity(arguments.len());
    let windows = crate::model::targets_windows(explicit_target(arguments));
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        // Option operands are paths or definitions, not independent switches.
        if VALUE_OPTIONS.contains(&argument.as_str())
            || matches!(argument.as_str(), "-x" | "-Xclang" | "-Xpreprocessor" | "-mllvm")
        {
            normalized.push(argument.clone());
            if let Some(value) = arguments.next() {
                normalized.push(value.clone());
            }
            continue;
        }
        // GNU-style options keep their Clang meaning; only slash spellings are CL switches here.
        if windows && argument.starts_with('/') {
            crate::postgres_flags::translate_msvc_option(
                argument,
                &mut arguments,
                &mut normalized,
            )?;
            continue;
        }
        let Some(forwarded) = argument.strip_prefix("-Wp,") else {
            normalized.push(argument.clone());
            continue;
        };
        let mut forwarded = forwarded.split(',');
        while let Some(option) = forwarded.next() {
            let definition = if matches!(option, "-D" | "-U") {
                let value =
                    forwarded.next().filter(|value| !value.is_empty()).ok_or_else(|| {
                        FrontendError::Arguments(format!("{argument} requires a macro name"))
                    })?;
                format!("{option}{value}")
            } else if option.starts_with("-D") || option.starts_with("-U") {
                option.to_owned()
            } else {
                return Err(FrontendError::Arguments(format!(
                    "{argument} forwards an unsupported preprocessor action {option}"
                )));
            };
            validate_fact_override(definition.starts_with("-D"), &definition[2..])?;
            normalized.push(definition);
        }
    }
    Ok(normalized)
}

/// Consume the remaining pair of `-Xclang -c-isystem -Xclang PATH` without reinterpreting the path.
fn forwarded_c_include<'a>(
    arguments: &mut impl Iterator<Item = &'a String>,
) -> Result<&'a str, FrontendError> {
    match (arguments.next().map(String::as_str), arguments.next().map(String::as_str)) {
        (Some("-Xclang"), Some(path)) if !path.contains('\0') => Ok(path),
        _ => Err(FrontendError::Arguments(
            "-Xclang -c-isystem requires -Xclang and a path without NUL bytes".into(),
        )),
    }
}

/// Reject extra inputs, driver actions, and hidden configuration that could change or bypass the
/// inspected C phase.
fn validate_arguments(arguments: &[String]) -> Result<(), FrontendError> {
    // Clang expands response files before parsing options, including their path operands.
    if let Some(argument) = arguments.iter().find(|argument| argument.starts_with('@')) {
        return Err(FrontendError::Arguments(format!(
            "response file {argument} is unsupported for reproducible analysis"
        )));
    }
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument.contains('\0') {
            return Err(FrontendError::Arguments("an argument contains a NUL byte".into()));
        }
        if argument == "-x" {
            match arguments.next().map(String::as_str) {
                Some("c" | "c-header") => continue,
                _ => {
                    return Err(FrontendError::Arguments(
                        "analysis requires C language mode".into(),
                    ));
                }
            }
        }
        if argument == "-Xclang" {
            match arguments.next().map(String::as_str) {
                Some("-c-isystem") => {
                    forwarded_c_include(&mut arguments)?;
                    continue;
                }
                Some(
                    "--dependent-lib=msvcrt"
                    | "--dependent-lib=msvcrtd"
                    | "--dependent-lib=libcmt"
                    | "--dependent-lib=libcmtd"
                    | "--dependent-lib=oldnames"
                    | "-flto-visibility-public-std",
                ) => continue,
                _ => {}
            }
            return Err(FrontendError::Arguments(
                "only C include paths and verified MSVC CRT cc1 options may be forwarded with -Xclang".into(),
            ));
        }
        if VALUE_OPTIONS.contains(&argument.as_str()) {
            match arguments.next() {
                Some(value) if !value.contains('\0') => {
                    if argument == "-D" || argument == "-U" {
                        validate_fact_override(argument == "-D", value)?;
                    }
                    continue;
                }
                _ => {
                    return Err(FrontendError::Arguments(format!(
                        "{argument} requires a value without NUL bytes"
                    )));
                }
            }
        }
        if let Some(value) = argument.strip_prefix("-D") {
            validate_fact_override(true, value)?;
        } else if let Some(value) = argument.strip_prefix("-U") {
            validate_fact_override(false, value)?;
        }
        if !argument.starts_with('-') || argument == "-" {
            return Err(FrontendError::Arguments(format!(
                "additional input {argument} is unsupported"
            )));
        }
        if argument.starts_with("-x") && !matches!(argument.as_str(), "-xc" | "-xc-header") {
            return Err(FrontendError::Arguments("analysis requires C language mode".into()));
        }
        if matches!(
            argument.as_str(),
            "-c" | "-S"
                | "-E"
                | "-fsyntax-only"
                | "-M"
                | "-MM"
                | "-MD"
                | "-MMD"
                | "-Xclang"
                | "-Xpreprocessor"
                | "-cc1"
                | "--"
        ) || argument.starts_with("-o")
            || argument.starts_with("--output")
            || argument.starts_with("-MF")
            || argument.starts_with("-MJ")
            || argument.starts_with("-MT")
            || argument.starts_with("-MQ")
            || argument.starts_with("-save-temps")
            || argument.starts_with("--save-temps")
            || argument.starts_with("-fplugin")
            || argument.starts_with("-fmodules")
            || argument.starts_with("-fmodule-")
            || argument.starts_with("-include-pch")
            || argument.starts_with("-working-directory")
            || argument.starts_with("-Wp,")
            || argument.starts_with("-Xclang")
            || argument.starts_with("-Xpreprocessor")
            || argument == "--config"
            || argument.starts_with("--config=")
            // Clang's long -D/-U aliases would bypass the protected macro-name checks.
            || argument.starts_with("--define-macro")
            || argument.starts_with("--undefine-macro")
        {
            return Err(FrontendError::Arguments(format!(
                "{argument} is unsupported for reproducible analysis"
            )));
        }
    }
    Ok(())
}

/// Read the macro name from a -D (`define`) or -U operand.
///
/// Clang writes the operand into its predefines buffer as `#define`/`#undef` text without trimming
/// the name, so leading whitespace still names a macro and a line break adds another directive.
/// Require an identifier at the start, followed only by the end, `=` or a `-D` parameter list, and
/// refuse line breaks anywhere so every definition is exactly the one this name describes.
fn macro_option_name(define: bool, value: &str) -> Result<&str, FrontendError> {
    let end = value
        .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .unwrap_or(value.len());
    let (name, rest) = value.split_at(end);
    if name.is_empty()
        || name.starts_with(|character: char| character.is_ascii_digit())
        || !(rest.is_empty() || (define && (rest.starts_with('=') || rest.starts_with('('))))
        || value.contains(['\n', '\r'])
    {
        let (option, form) = if define { ("-D", "definition") } else { ("-U", "name") };
        return Err(FrontendError::Arguments(format!(
            "{option} operand {value:?} is not a single-line macro {form}"
        )));
    }
    Ok(name)
}

/// Prevent -D/-U options from forging protected target macros that serve as semantic witnesses.
fn validate_fact_override(define: bool, value: &str) -> Result<(), FrontendError> {
    let name = macro_option_name(define, value)?;
    let protected = matches!(
        name,
        "__CHAR_BIT__"
            | "__CHAR_UNSIGNED__"
            | "__BYTE_ORDER__"
            | "__ORDER_LITTLE_ENDIAN__"
            | "__ORDER_BIG_ENDIAN__"
            | "__ORDER_PDP_ENDIAN__"
            | "__STDC__"
            | "__STDC_VERSION__"
            | "__STDC_HOSTED__"
            | "__STRICT_ANSI__"
            | "__SCHAR_MAX__"
            | "__SHRT_MAX__"
            | "__INT_MAX__"
            | "__LONG_MAX__"
            | "__LONG_LONG_MAX__"
            | "__SIZE_TYPE__"
            | "__PTRDIFF_TYPE__"
            | "__INTMAX_TYPE__"
            | "__UINTMAX_TYPE__"
            | "__INTPTR_TYPE__"
            | "__UINTPTR_TYPE__"
            | "__WCHAR_TYPE__"
            | "__WINT_TYPE__"
            | "__ARM_EABI__"
            | "__ARM_PCS"
            | "__ARM_PCS_VFP"
            | "_CALL_ELF"
            | "__riscv_float_abi_soft"
            | "__riscv_float_abi_single"
            | "__riscv_float_abi_double"
            | "__FAST_MATH__"
            | "__FINITE_MATH_ONLY__"
    ) || name.starts_with("__SIZEOF_")
        || name.starts_with("__pgrx_c_")
        // Floating representation macros and __FLT_EVAL_METHOD__, the only witness of excess
        // precision, decide whether float values and arithmetic can lower to Rust.
        || ["__FLT_", "__DBL_", "__LDBL_"].into_iter().any(|prefix| name.starts_with(prefix))
        || (name.ends_with("_TYPE__") && (name.starts_with("__INT") || name.starts_with("__UINT")));
    if protected {
        return Err(FrontendError::Arguments(format!(
            "{name} is a compiler target fact; use compiler target/language options instead of macro overrides"
        )));
    }
    Ok(())
}

/// Exercise this phase’s semantic boundaries with owned fixtures.
/// These regressions check accepted proofs and explicit refusals without changing production
/// headers or weakening the C identity and evaluation contracts.
#[cfg(test)]
mod tests {
    use super::*;

    use crate::SCANNER_LOCK;

    /// Zig supplies C++ search paths even when its bindgen consumer inspects C.
    #[test]
    fn zig_cxx_include_operands_remain_opaque() {
        let arguments = [
            "--target=x86_64-unknown-linux-gnu",
            "-cxx-isystem",
            r"D:\Zig SDK\lib\libcxx\include",
            "-cxx-isystem",
            "--target=x86_64-pc-windows-msvc",
        ]
        .map(str::to_owned);
        assert_eq!(explicit_target(&arguments), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(prepare_arguments(&arguments).unwrap(), arguments);
        validate_arguments(&arguments).unwrap();
    }

    /// Only the C-specific include forwarding emitted by Zig joins the reviewed cc1 options.
    #[test]
    fn zig_c_include_forwarding_requires_its_complete_operand() {
        let arguments = [
            "--target=x86_64-unknown-linux-gnu",
            "-Xclang",
            "-c-isystem",
            "-Xclang",
            r"D:\Zig SDK\lib\libc\include",
        ]
        .map(str::to_owned);
        assert_eq!(prepare_arguments(&arguments).unwrap(), arguments);
        validate_arguments(&arguments).unwrap();
        for arguments in [
            vec!["-Xclang", "-c-isystem"],
            vec!["-Xclang", "-c-isystem", "-Xclang"],
            vec!["-Xclang", "-c-isystem", "include"],
            vec!["-Xclang", "-c-isystem", "-I", "include"],
            vec!["-Xclang", "-c-isystem", "-Xclang", "bad\0path"],
            vec!["-Xclang", "-D__STDC_VERSION__=1"],
            vec!["-Xclang", "-cxx-isystem", "-Xclang", "include"],
            vec!["-cxx-isystem"],
            vec!["-cxx-isystem", "bad\0path"],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(validate_arguments(&arguments).is_err(), "{arguments:?}");
        }
    }

    /// Clang expands response files before consuming include operands, which could inject -D/-U.
    #[test]
    fn response_files_cannot_hide_in_option_operands() {
        let directory = tempfile::tempdir().unwrap();
        let response = directory.path().join("protected overrides.rsp");
        std::fs::write(&response, "-D__STDC_VERSION__=1 -U__SIZE_TYPE__\n").unwrap();
        let response = format!("@{}", response.display());
        for arguments in [
            vec![response.as_str()],
            vec!["-isystem", response.as_str()],
            vec!["-cxx-isystem", response.as_str()],
            vec!["-Xclang", "-c-isystem", "-Xclang", response.as_str()],
            vec!["-I", response.as_str()],
            vec!["-D", response.as_str()],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(validate_arguments(&arguments).is_err(), "{arguments:?}");
        }
    }

    /// An absent C search directory can acquire a header after inspection.
    #[test]
    fn zig_c_include_forwarding_tracks_missing_search_roots() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("not created yet");
        let arguments = [
            "-Xclang".into(),
            "-c-isystem".into(),
            "-Xclang".into(),
            missing.to_str().unwrap().into(),
        ];
        let inputs =
            build_inputs(&arguments, "", BTreeSet::new(), &CompilerSearch::default()).unwrap();
        assert!(inputs.directories.contains(&missing));
    }

    /// Native Windows switches retain definitions, paths, optimization, and plain-char choices,
    /// without reinterpreting option operands or allowing protected C fact overrides.
    #[test]
    fn msvc_argument_normalization_preserves_profile_controls_and_paths() {
        let original = [
            "--target=x86_64-pc-windows-msvc",
            "/DNAME=73",
            "/UOLD",
            "/I",
            r"C:\Program Files\Postgres\include",
            "/O2",
            "/J",
            "/MD",
            "/std:c17",
            "/TC",
            "/nologo",
            "-I",
            "/Data/include",
        ]
        .map(str::to_owned);
        let normalized = normalize_arguments(&original).unwrap();
        assert_eq!(
            normalized,
            [
                "--target=x86_64-pc-windows-msvc",
                "-DNAME=73",
                "-UOLD",
                r"-IC:\Program Files\Postgres\include",
                "-O3",
                "-fomit-frame-pointer",
                "-ffunction-sections",
                "-funsigned-char",
                "-fms-runtime-lib=dll",
                "-std=c17",
                "-x",
                "c",
                "-I",
                "/Data/include"
            ]
        );
        validate_arguments(&normalized).unwrap();
        assert!(
            normalize_arguments(&[
                "--target=x86_64-pc-windows-msvc".into(),
                "/unknown-semantics".into()
            ])
            .is_err()
        );
        assert!(
            validate_arguments(
                &normalize_arguments(&[
                    "--target=x86_64-pc-windows-msvc".into(),
                    "/D__SIZE_TYPE__=unsigned int".into()
                ])
                .unwrap()
            )
            .is_err()
        );
    }

    /// Meson-built MSVC PostgreSQL records warning switches such as `/wd4018` in CFLAGS. Raw CL
    /// switches must use the same reviewed table as recorded flags instead of a narrower copy.
    #[test]
    fn raw_msvc_switches_use_the_recorded_flag_translation() {
        let recorded = r"/wd4018 /wd4244 /W3 /O2 /Zi /DWIN32 /I C:\pg\include /nologo /std:c11 /external:anglebrackets /external:W0 /w24062 /we4013";
        let raw = std::iter::once("--target=x86_64-pc-windows-msvc".to_owned())
            .chain(crate::split_recorded_cflags(recorded, true).unwrap().unwrap())
            .collect::<Vec<_>>();
        let mut expected = vec!["--target=x86_64-pc-windows-msvc".to_owned()];
        expected.extend(crate::postgres_clang_flags(recorded, true).unwrap());
        assert_eq!(normalize_arguments(&raw).unwrap(), expected);
        validate_arguments(&expected).unwrap();
    }

    /// Only real target options choose metadata conventions; the last one overrides the host.
    #[test]
    fn explicit_targets_ignore_other_option_operands() {
        for selector in ["-target", "--target", "-target=", "--target="] {
            let mut arguments = vec!["--target=x86_64-pc-windows-msvc".to_owned()];
            if selector.ends_with('=') {
                arguments.push(format!("{selector}aarch64-unknown-linux-gnu"));
            } else {
                arguments.extend([selector.into(), "aarch64-unknown-linux-gnu".into()]);
            }
            for option in ["-I", "-D", "-Xclang", "--gcc-triple", "/I", "/D", "/FI"] {
                arguments.extend([option.into(), "--target=x86_64-pc-windows-msvc".into()]);
            }
            assert_eq!(explicit_target(&arguments), Some("aarch64-unknown-linux-gnu"));
        }
        assert_eq!(explicit_target(&["-I".into(), "--target=x86_64-pc-windows-msvc".into()]), None);
    }

    /// A Windows-looking operand cannot enable CL translation for an explicit Unix target.
    #[test]
    fn explicit_unix_targets_disable_windows_argument_normalization() {
        let arguments = [
            "--target=x86_64-pc-windows-msvc",
            "--target=aarch64-unknown-linux-gnu",
            "-I",
            "/sdk/x86_64-pc-windows-msvc",
            "/DVALUE=7",
        ]
        .map(str::to_owned);
        for arguments in [&arguments[..], &arguments[1..]] {
            assert_eq!(normalize_arguments(arguments).unwrap(), arguments);
            assert_eq!(prepare_arguments(arguments).unwrap(), arguments);
            assert!(
                validate_arguments(arguments).is_err(),
                "a GNU profile must not accept raw CL switches"
            );
        }
    }

    /// Raw CL runtime controls fold after base normalization, preserving forwarded user overrides
    /// and cross-GCC option operands even when their spelling resembles another target or selector.
    #[test]
    fn normalized_runtime_controls_preserve_cross_driver_operands() {
        let raw = [
            "--target",
            "x86_64-pc-windows-msvc19.20.0",
            "/MDd",
            "/MT",
            "-Wp,-U_DLL,-D_DEBUG=7",
            "-ccc-gcc-name",
            "-fms-runtime-lib=dll",
            "--gcc-triple",
            "--target=aarch64-unknown-linux-gnu",
        ]
        .map(str::to_owned);
        let prepared = prepare_arguments(&raw).unwrap();
        validate_arguments(&prepared).unwrap();
        assert!(prepared.contains(&"--dependent-lib=libcmt".into()));
        assert!(!prepared.contains(&"--dependent-lib=msvcrt".into()));
        assert!(prepared.windows(2).any(|pair| pair == ["-ccc-gcc-name", "-fms-runtime-lib=dll"]));
        assert!(
            prepared
                .windows(2)
                .any(|pair| pair == ["--gcc-triple", "--target=aarch64-unknown-linux-gnu"])
        );
        assert!(
            prepared.iter().position(|arg| arg == "-U_DLL").unwrap()
                > prepared.iter().position(|arg| arg == "-D_MT").unwrap()
        );
        assert!(prepared.iter().any(|arg| arg == "-D_DEBUG=7"));
        assert_eq!(prepare_arguments(&prepared).unwrap(), prepared);
        let overridden = [
            "--target=x86_64-pc-windows-msvc",
            "-fms-runtime-lib=dll",
            "--target=aarch64-unknown-linux-gnu",
        ]
        .map(str::to_owned);
        assert_eq!(prepare_arguments(&overridden).unwrap(), overridden);
        // Only an MSVC target keeps incompatible pointer types a warning, once, ahead of any
        // explicit warning option.
        let msvc = ["--target=x86_64-pc-windows-msvc", "-Werror=incompatible-pointer-types"]
            .map(str::to_owned);
        let prepared = prepare_arguments(&msvc).unwrap();
        assert_eq!(prepared[0], MSVC_POINTER_TYPE_WARNING);
        assert_eq!(prepared[1..], msvc);
        assert_eq!(prepare_arguments(&prepared).unwrap(), prepared);
        let opaque = ["--target=x86_64-pc-windows-msvc", "-Xclang", "/MD"].map(str::to_owned);
        assert_eq!(normalize_arguments(&opaque).unwrap(), opaque);
        assert!(validate_arguments(&opaque).is_err());
    }

    /// Header-name tokens reject delimiters and line breaks instead of applying C string escaping.
    #[test]
    fn header_paths_are_checked_as_header_name_tokens() {
        for spelling in ["bad\"name.h", "bad\nname.h", "bad\rname.h", "bad\0name.h"] {
            assert!(c_header_path(Path::new(spelling)).is_err());
        }
        if cfg!(windows) {
            assert_eq!(
                c_header_path(Path::new(r"\\?\C:\pg\include\test.h")).unwrap(),
                "C:/pg/include/test.h"
            );
            assert_eq!(
                c_header_path(Path::new(r"\\?\UNC\server\share\test.h")).unwrap(),
                "//server/share/test.h"
            );
        } else {
            assert_eq!(c_header_path(Path::new(r"back\slash.h")).unwrap(), r"back\slash.h");
        }
    }

    /// Undo only Clang's actual textual filename escaping, keeping Windows separators and spaces.
    #[test]
    fn inclusion_witness_preserves_escaped_physical_paths() {
        let paths = [
            r"C:\Program Files\PostgreSQL\include\postgres.h",
            r"\\server\share\header.h",
            r#"quote"name.h"#,
            r"literal\n.h",
            "space and ünicode.h",
        ];
        let witness = paths
            .iter()
            .map(|path| path.replace('\\', "\\\\").replace('"', "\\\""))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        let expected = paths
            .into_iter()
            .map(|path| input_path(Path::new(path)).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(split_header_witness(&witness, "clang -cc1").unwrap().included, expected);
        assert!(split_header_witness("", "clang -cc1").unwrap().included.is_empty());
    }

    /// Refuse truncated, malformed and ambiguous newline encodings instead of guessing filenames.
    #[test]
    fn inclusion_witness_rejects_unproved_filename_spellings() {
        for witness in [
            "unfinished.h",
            "unfinished\\\n",
            "bad\\z.h\n",
            "bad\\n.h\n",
            "bad\"name.h\n",
            "bad\0name.h\n",
            "\n",
        ] {
            assert!(
                matches!(
                    split_header_witness(witness, "clang -cc1"),
                    Err(FrontendError::Output(_))
                ),
                "{witness:?}"
            );
        }
    }

    /// Only an argv-proved ordered prefix is dependency-only; repeated entries and a later actual
    /// include of the same file must not hide a physical inclusion disagreement.
    #[test]
    fn inclusion_witness_separates_explicit_dependencies_without_hiding_headers() {
        let directory = tempfile::tempdir().unwrap();
        let dependency = directory.path().join("driver metadata.json");
        let header = directory.path().join("actual.h");
        for path in [&dependency, &header] {
            std::fs::write(path, "\n").unwrap();
        }
        let argument = format!("-fdepfile-entry={}", dependency.display());
        let verbose = ["clang", "-cc1", &argument, &argument]
            .into_iter()
            .map(|argument| shlex::try_quote(argument).unwrap().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let record =
            |path: &Path| path.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"") + "\n";
        let witness = record(&dependency).repeat(3) + &record(&header);
        let result = split_header_witness(&witness, &verbose).unwrap();
        assert_eq!(result.dependencies, BTreeSet::from([dependency.clone()]));
        assert_eq!(result.included, BTreeSet::from([dependency.clone(), header.clone()]));
        let inputs =
            build_inputs(&[], &verbose, result.dependencies, &CompilerSearch::default()).unwrap();
        verify_input_files(&inputs).unwrap();
        std::fs::write(&dependency, "changed\n").unwrap();
        assert!(verify_input_files(&inputs).is_err(), "dependency-only changes invalidate facts");
        assert!(split_header_witness(&record(&header), &verbose).is_err());
        assert!(split_header_witness("", &verbose).is_err());
        let undeclared = split_header_witness(&witness, "clang -cc1").unwrap();
        assert!(undeclared.dependencies.is_empty());
        assert_eq!(undeclared.included, result.included);
    }

    /// A real Darwin SDK profile admits agreed C headers and fingerprints every driver dependency,
    /// including SDK metadata when that installed Clang version reports it.
    #[cfg(target_os = "macos")]
    #[test]
    fn native_sdk_metadata_is_tracked_without_being_a_c_header() {
        let _lock = SCANNER_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let header = directory.path().join("sdk.h");
        std::fs::write(&header, "#include <stddef.h>\n#define SDK_VALUE(value) ((value) + 1)\n")
            .unwrap();
        let sdk = run_compiler(Path::new("xcrun"), &["--show-sdk-path".into()]).unwrap();
        let sdk = sdk.stdout.trim();
        let scanner = MacroScanner::new().unwrap();
        let frontend = inspect(&scanner, &header, &["-isysroot".into(), sdk.into()], None)
            .expect("the real SDK driver and libclang must agree on actual C headers");
        let profile = frontend.profile();
        let dependencies = preprocess(
            &profile.compiler.executable,
            &header,
            &profile.arguments,
            &["-M", "-MT", "sdk_probe"],
        )
        .unwrap();
        let dependencies = parse_dependencies(&dependencies.stdout).unwrap();
        assert!(!dependencies.is_empty(), "the original SDK header must have dependencies");
        for dependency in dependencies {
            assert!(profile.inputs.fingerprints[&dependency].is_some());
            assert!(profile.inputs.fingerprints[&dependency.canonicalize().unwrap()].is_some());
        }
    }

    /// Optional probe batches drop the selected candidates that own a driver error and bisect
    /// failures without an owner, including oversized diagnostics. Other errors propagate.
    #[cfg(unix)]
    #[test]
    fn optional_probe_failures_without_owners_bisect() {
        use std::os::unix::process::ExitStatusExt;
        let owners = |error| failure_owners(error, "__probe_", &[1, 3]);
        let failed = FrontendError::CompilerFailed {
            compiler: "clang".into(),
            status: ExitStatus::from_raw(1 << 8),
            diagnostics: "__probe_3:1:9: error: owned\n__probe_2:1:9: error: unselected\n\
                          __probe_1:1:9: warning: not an error\n"
                .into(),
        };
        assert_eq!(owners(failed).unwrap(), BTreeSet::from([3]));
        assert!(owners(FrontendError::OutputLimit("clang".into())).unwrap().is_empty());
        assert!(matches!(
            owners(FrontendError::Environment("changed".into())),
            Err(FrontendError::Environment(_))
        ));
    }

    /// A tool ended by a signal reports `CompilerTerminated` with what it wrote before the
    /// signal, and optional probe batches propagate it instead of bisecting. An ordinary
    /// nonzero exit remains `CompilerFailed`.
    #[cfg(unix)]
    #[test]
    fn signalled_tools_are_terminated_rather_than_failed() {
        use std::os::unix::process::ExitStatusExt;
        let shell =
            |script: &str| run_compiler(Path::new("/bin/sh"), &["-c".into(), script.into()]);
        let Err(terminated) = shell("printf partial >&2; kill -KILL $$") else {
            panic!("a killed tool cannot succeed");
        };
        assert!(
            matches!(
                &terminated,
                FrontendError::CompilerTerminated { status, diagnostics, .. }
                    if status.signal() == Some(9) && diagnostics == "partial"
            ),
            "{terminated:?}"
        );
        assert!(matches!(
            failure_owners(terminated, "__probe_", &[1]),
            Err(FrontendError::CompilerTerminated { .. })
        ));
        assert!(matches!(
            shell("exit 3"),
            Err(FrontendError::CompilerFailed { status, .. }) if status.code() == Some(3)
        ));
    }

    /// Tool failures name the tool that failed: the archiver runs through the same invocation
    /// path as Clang, and a build log must not blame Clang for an llvm-ar failure.
    #[cfg(unix)]
    #[test]
    fn tool_failures_name_the_tool_path() {
        use std::os::unix::process::ExitStatusExt;
        let tool = PathBuf::from("/usr/lib/llvm-14/bin/llvm-ar");
        let messages = [
            FrontendError::CompilerIo {
                compiler: tool.clone(),
                source: io::Error::from(io::ErrorKind::NotFound),
            },
            FrontendError::CompilerFailed {
                compiler: tool.clone(),
                status: ExitStatus::from_raw(1 << 8),
                diagnostics: "llvm-ar: error: unknown format".into(),
            },
            FrontendError::OutputLimit(tool),
        ]
        .map(|error| error.to_string());
        let [io, failed, limit] = &messages;
        assert!(io.starts_with("could not run /usr/lib/llvm-14/bin/llvm-ar: "), "{io}");
        assert!(
            failed.starts_with("/usr/lib/llvm-14/bin/llvm-ar failed (")
                && failed.ends_with("): llvm-ar: error: unknown format"),
            "{failed}"
        );
        assert!(limit.starts_with("/usr/lib/llvm-14/bin/llvm-ar exceeded the "), "{limit}");
        for message in &messages {
            assert!(!message.contains("Clang"), "{message}");
        }
    }

    /// A Debian `clang-14` driver archives with its own release's llvm-ar, which is installed
    /// as `llvm-ar-14` beside it and as `llvm-ar` beside its resolved path, rather than with a
    /// system ar that cannot index foreign objects or the default release's `/usr/bin/llvm-ar`.
    #[cfg(unix)]
    #[test]
    fn native_archiver_follows_debian_llvm_layouts() {
        let root = tempfile::tempdir().unwrap();
        let usr_bin = root.path().join("usr/bin");
        let llvm_bin = root.path().join("usr/lib/llvm-14/bin");
        std::fs::create_dir_all(&usr_bin).unwrap();
        std::fs::create_dir_all(&llvm_bin).unwrap();
        let tool = |path: PathBuf| {
            std::fs::write(&path, "owned test marker; never executed").unwrap();
            path
        };
        tool(llvm_bin.join("clang"));
        let compiler = usr_bin.join("clang-14");
        std::os::unix::fs::symlink("../lib/llvm-14/bin/clang", &compiler).unwrap();
        let (object, archive) = (root.path().join("support.o"), root.path().join("support.a"));
        let archiver = || native_archive_command(&compiler, false, &object, &archive).unwrap().0;
        assert_eq!(archiver(), PathBuf::from("ar"));
        tool(llvm_bin.join("llvm-ar"));
        let resolved = compiler.canonicalize().unwrap().with_file_name("llvm-ar");
        assert_eq!(archiver(), resolved);
        let adjacent = tool(usr_bin.join("llvm-ar"));
        assert_eq!(archiver(), adjacent);
        let versioned = tool(usr_bin.join("llvm-ar-14"));
        assert_eq!(archiver(), versioned, "the default release's llvm-ar must not win");
        // Windows targets use the same llvm-ar in COFF mode when no llvm-lib is adjacent.
        std::fs::remove_file(&adjacent).unwrap();
        let (selected, arguments) =
            native_archive_command(&compiler, true, &object, &archive).unwrap();
        assert_eq!((selected, arguments[0].as_str()), (versioned, "--format=coff"));
    }

    /// Stop a still-running writer when its witness exceeds the shared output budget.
    #[cfg(unix)]
    #[test]
    fn inclusion_witness_limit_reaps_a_live_writer() {
        let witness = tempfile::NamedTempFile::new().unwrap();
        // Shell builtins keep the writer in the owned process: killing it cannot
        // leave a grandchild appending to the temporary file after this test.
        let script = format!("while :; do printf '%s' '{}' >> \"$1\"; done", "x".repeat(4096));
        let arguments = [
            "-c".into(),
            script,
            "pgrx-inclusion-limit".into(),
            witness.path().to_str().unwrap().into(),
        ];
        let result =
            run_compiler_with_input(Path::new("/bin/sh"), &arguments, None, Some(witness.path()));
        assert!(matches!(result, Err(FrontendError::OutputLimit(_))));
    }

    /// Compile a real versioned-MSVC COFF object and exercise production archive selection.
    /// No Windows SDK, Windows linker or llvm-lib installation is needed on a Unix host.
    #[test]
    fn versioned_msvc_native_objects_use_coff_archive_conventions() {
        let _lock = crate::SCANNER_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let header = directory.path().join("native.h");
        let source = directory.path().join("native.i");
        let object = directory.path().join("native.obj");
        let archive = directory.path().join("native.lib");
        std::fs::write(&header, "int native_probe(void);\n").unwrap();
        std::fs::write(&source, "int native_probe(void) { return 42; }\n").unwrap();
        let scanner = MacroScanner::new().unwrap();
        let frontend =
            inspect(&scanner, &header, &["--target=x86_64-pc-windows-msvc19.20.0".into()], None)
                .unwrap();
        let profile = frontend.profile();
        assert!(profile.target.triple.ends_with("-windows-msvc19.20.0"));
        assert!(profile.target.uses_msvc_abi());
        let arguments = native_object_arguments(profile, &source, &object).unwrap();
        assert!(!arguments.iter().any(|argument| argument == "-fPIC"));
        run_compiler(&profile.compiler.executable, &arguments).unwrap();
        let bytes = std::fs::read(&object).unwrap();
        assert_eq!(&bytes[..2], &[0x64, 0x86], "native support must contain AMD64 COFF");
        let directives = |bytes: &[u8]| {
            let sections = u16::from_le_bytes(bytes[2..4].try_into().unwrap()) as usize;
            let optional = u16::from_le_bytes(bytes[16..18].try_into().unwrap()) as usize;
            let section = bytes[20 + optional..20 + optional + sections * 40]
                .as_chunks::<40>()
                .0
                .iter()
                .find(|section| &section[..8] == b".drectve")
                .expect("MSVC native objects retain POSIX compatibility linker directives");
            let length = u32::from_le_bytes(section[16..20].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(section[20..24].try_into().unwrap()) as usize;
            std::str::from_utf8(bytes.get(offset..offset + length).unwrap())
                .unwrap()
                .split_whitespace()
                .map(|directive| directive.trim_matches('"').to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            directives(&bytes),
            ["/DEFAULTLIB:oldnames.lib"],
            "unrecorded CRT flags must not invent a CRT library"
        );
        let original_arguments = profile.arguments.clone();
        let mut explicit = profile.clone();
        explicit.arguments.extend(
            crate::lower_msvc_runtime_flags(&["-fms-runtime-lib=dll".into()], true).unwrap(),
        );
        let explicit_arguments = native_object_arguments(&explicit, &source, &object).unwrap();
        assert_eq!(
            explicit_arguments
                .windows(2)
                .filter(|pair| *pair == ["-Xclang", "--dependent-lib=oldnames"])
                .count(),
            1,
            "an explicit runtime's compatibility library is not duplicated"
        );
        run_compiler(&profile.compiler.executable, &explicit_arguments).unwrap();
        assert_eq!(
            directives(&std::fs::read(&object).unwrap()),
            ["/DEFAULTLIB:msvcrt.lib", "/DEFAULTLIB:oldnames.lib"]
        );
        assert_eq!(profile.arguments, original_arguments, "native linkage preserves inspection");

        for (triple, msvc) in [
            ("x86_64-pc-windows-msvc", true),
            ("aarch64-pc-windows-msvc19.33.0", true),
            ("x86_64-pc-windows-msvc-preview", false),
            ("x86_64-pc-windows-msvc19.33.0-extra", false),
            ("x86_64-pc-windows-gnu", false),
            ("x86_64-unknown-linux-gnu", false),
            ("aarch64-apple-darwin", false),
        ] {
            let mut target = profile.target.clone();
            target.triple = triple.into();
            assert_eq!(target.uses_msvc_abi(), msvc, "{triple}");
        }
        let bin = directory.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let compiler = bin.join(if cfg!(windows) { "clang.exe" } else { "clang" });
        let ar = format!("llvm-ar{}", std::env::consts::EXE_SUFFIX);
        let lib = format!("llvm-lib{}", std::env::consts::EXE_SUFFIX);
        let (selected, arguments) =
            native_archive_command(&compiler, true, &object, &archive).unwrap();
        assert_eq!(selected, PathBuf::from(&ar), "missing COFF archiver never falls back to ar");
        assert_eq!(
            arguments,
            ["--format=coff", "crs", archive.to_str().unwrap(), object.to_str().unwrap()]
        );
        let llvm_ar = bin.join(ar);
        std::fs::write(&llvm_ar, "owned test marker; never executed").unwrap();
        let (selected, arguments) =
            native_archive_command(&compiler, true, &object, &archive).unwrap();
        assert_eq!(selected, llvm_ar);
        assert_eq!(arguments[0], "--format=coff");
        let adjacent = bin.join(lib);
        std::fs::write(&adjacent, "owned test marker; never executed").unwrap();
        let (selected, arguments) =
            native_archive_command(&compiler, true, &object, &archive).unwrap();
        assert_eq!(selected, adjacent);
        assert_eq!(
            arguments,
            [format!("/OUT:{}", archive.to_str().unwrap()), object.to_str().unwrap().into()]
        );
        let (selected, arguments) =
            native_archive_command(&compiler, false, &object, &archive).unwrap();
        assert_eq!(selected, llvm_ar);
        assert_eq!(arguments, ["crs", archive.to_str().unwrap(), object.to_str().unwrap()]);
        let missing = directory.path().join("without-tools/clang");
        assert_eq!(
            native_archive_command(&missing, false, &object, &archive).unwrap().0,
            PathBuf::from("ar")
        );
        for triple in ["x86_64-pc-windows-gnu", "i686-w64-mingw32", "aarch64-pc-win32"] {
            let mut windows = profile.clone();
            windows.target.triple = triple.into();
            assert!(crate::model::is_windows_triple(triple));
            assert!(
                !native_object_arguments(&windows, &source, &object)
                    .unwrap()
                    .contains(&"-fPIC".into()),
                "{triple}"
            );
            assert!(
                !native_object_arguments(&windows, &source, &object)
                    .unwrap()
                    .contains(&"--dependent-lib=oldnames".into()),
                "{triple} is outside the verified MSVC ABI"
            );
        }
        let mut unix = profile.clone();
        unix.target.triple = "x86_64-unknown-linux-gnu".into();
        assert!(
            native_object_arguments(&unix, &source, &object).unwrap().contains(&"-fPIC".into())
        );
        assert!(
            !native_object_arguments(&unix, &source, &object)
                .unwrap()
                .contains(&"--dependent-lib=oldnames".into())
        );
        for flag in ["-fno-profile-arcs", "-fno-test-coverage", "-fvisibility=hidden"] {
            assert!(
                native_object_arguments(profile, &source, &object).unwrap().contains(&flag.into())
            );
        }
    }

    /// Permit only the closed cc1 CRT options; arbitrary forwarding remains refused.
    #[test]
    fn runtime_cc1_forwarding_is_closed() {
        for mode in ["dll", "dll_dbg", "static", "static_dbg"] {
            let lowered = crate::lower_msvc_runtime_flags(
                &[format!("-fms-runtime-lib={mode}"), "-U_DEBUG".into()],
                true,
            )
            .unwrap();
            validate_arguments(&lowered).unwrap();
            let (_, unsupported) = semantic_options(&lowered, "clang -cc1\n").unwrap();
            assert!(unsupported.is_empty(), "{lowered:?}");
        }
        for operand in [
            "--dependent-lib=arbitrary",
            "-D_DEBUG",
            "-fpack-struct=1",
            "--dependent-lib=oldnames\0",
        ] {
            assert!(validate_arguments(&["-Xclang".into(), operand.into()]).is_err(), "{operand}");
        }
        assert!(validate_arguments(&["-Xclang".into()]).is_err());
    }

    /// Preserve native drive, UNC, and ordinary backslash spellings in Clang dependencies.
    #[test]
    fn dependency_paths_retain_native_backslash_separators() {
        let paths = [
            r"D:\a\pgrx\pgrx\pgrx-c-macros\tests\fixtures\field_adapters.h",
            r"\\server\share\postgres\header.h",
            r"/tmp/literal\backslash.h",
        ];
        let output = format!("pgrx_c_macros: {}\n", paths.join(" "));
        let actual = parse_dependencies(&output).unwrap();
        let expected = paths
            .into_iter()
            .map(|path| input_path(Path::new(path)).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);
    }

    /// Undo only Clang's filename escapes, including separators immediately before spaces or hashes.
    #[test]
    fn dependency_paths_decode_clang_space_hash_and_dollar_quoting() {
        let output = concat!(
            r"pgrx_c_macros: C:\Program\ Files\postgres.h ",
            r"C:\root\\\ leading.h ",
            r"C:\root\\#header.h ",
            r"/tmp/dollar$$name.h ",
            r"/tmp/literal\\slashes.h ",
            r"/tmp/many\\\\\ spaces.h ",
            r"/tmp/backslash\$$dollar.h",
            "\n",
        );
        let paths = [
            r"C:\Program Files\postgres.h",
            r"C:\root\ leading.h",
            r"C:\root\#header.h",
            r"/tmp/dollar$name.h",
            r"/tmp/literal\\slashes.h",
            r"/tmp/many\\ spaces.h",
            r"/tmp/backslash\$dollar.h",
        ];
        let actual = parse_dependencies(output).unwrap();
        let expected = paths
            .into_iter()
            .map(|path| input_path(Path::new(path)).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);
    }

    /// Accept wrapped LF/CRLF dependency lists without treating filename backslashes as continuations.
    #[test]
    fn dependency_line_continuations_are_separate_from_filename_backslashes() {
        let output = "pgrx_c_macros: first.h \\\n second.h \\\r\n third.h\n";
        let actual = parse_dependencies(output).unwrap();
        let expected = ["first.h", "second.h", "third.h"]
            .into_iter()
            .map(|path| input_path(Path::new(path)).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);

        let actual = parse_dependencies("pgrx_c_macros: /tmp/ends\\\n").unwrap();
        assert_eq!(actual, BTreeSet::from([input_path(Path::new(r"/tmp/ends\")).unwrap()]));
    }

    /// Refuse incomplete dependency structure instead of tracking a truncated or fabricated input.
    #[test]
    fn dependency_output_rejects_missing_target_and_unfinished_continuations() {
        for output in ["missing-target.h", "pgrx_c_macros: \\", "pgrx_c_macros: \\\rbroken.h"] {
            assert!(matches!(parse_dependencies(output), Err(FrontendError::Output(_))));
        }
    }

    /// Checks optional offsetof failures cannot hide required fact errors.
    #[test]
    fn optional_offsetof_failures_cannot_hide_required_fact_errors() {
        assert!(only_offsetof_errors(
            "pgrx_c_offsetof_proof:7:1: error: static assertion failed: pgrx_offsetof_layout\n1 error generated.\n"
        ));
        assert!(!only_offsetof_errors(
            "<stdin>:2:1: error: static assertion failed: pgrx_size_type\npgrx_c_offsetof_proof:7:1: error: static assertion failed: pgrx_offsetof_layout\n2 errors generated.\n"
        ));
        assert!(!only_offsetof_errors("clang: error: unable to execute command\n"));
        assert!(!only_offsetof_errors(
            "pgrx_c_offsetof_proof:7:1: fatal error: internal compiler failure\n"
        ));
        assert!(!only_offsetof_errors(""));
    }

    /// Checks protection codegen options require exact reviewed spellings.
    #[test]
    fn protection_codegen_options_require_exact_reviewed_spellings() {
        let verbose = "clang -cc1 -fwrapv\n";
        for argument in [
            "-fstack-clash-protection",
            "-fno-stack-clash-protection",
            "-fcf-protection",
            "-fcf-protection=full",
            "-fcf-protection=branch",
            "-fcf-protection=return",
            "-fcf-protection=none",
        ] {
            let (overflow, unsupported) = semantic_options(&[argument.into()], verbose).unwrap();
            assert_eq!(overflow, SignedOverflow::Wrapping);
            assert!(unsupported.is_empty(), "reviewed codegen option: {argument}");
        }
        for argument in [
            "-fstack-clash-protection=other",
            "-fno-stack-clash-protection-other",
            "-fcf-protection=check",
            "-fcf-protection=unknown",
            "-fno-cf-protection",
            "-fstack-check",
            "-fpack-struct=1",
        ] {
            let (_, unsupported) = semantic_options(&[argument.into()], verbose).unwrap();
            assert_eq!(unsupported, [argument], "unreviewed/ABI option must stay gated");
        }
    }

    /// Check that reviewed LTO representation flags do not reject an otherwise supported C profile.
    #[test]
    fn lto_codegen_options_require_exact_reviewed_spellings() {
        let verbose = "clang -cc1 -fwrapv -flto=full\n";
        for argument in [
            "-flto",
            "-flto=full",
            "-flto=thin",
            "-flto=auto",
            "-flto=jobserver",
            "-fno-lto",
            "-ffat-lto-objects",
            "-fno-fat-lto-objects",
        ] {
            let (overflow, unsupported) = semantic_options(&[argument.into()], verbose).unwrap();
            assert_eq!(overflow, SignedOverflow::Wrapping);
            assert!(unsupported.is_empty(), "reviewed LTO option: {argument}");
        }
        for argument in ["-flto=unknown", "-ffat-lto-objects=unknown", "-fwhole-program"] {
            let (_, unsupported) = semantic_options(&[argument.into()], verbose).unwrap();
            assert_eq!(unsupported, [argument], "unreviewed option must stay gated");
        }
    }

    /// Admit reviewed packaging effects while preserving rejection of unknown value, ABI, or
    /// language changes and malformed forms of reviewed options.
    #[test]
    fn packaging_codegen_options_are_bounded_to_reviewed_effects() {
        for option in [
            "-fexceptions",
            "-fno-exceptions",
            "-fplt",
            "-fno-plt",
            "-fsemantic-interposition",
            "-fno-semantic-interposition",
            "-fprofile-arcs",
            "-fno-profile-arcs",
            "-ftest-coverage",
            "-fno-test-coverage",
            "-ffile-prefix-map=/build=/source",
            "-fdebug-prefix-map=/build=/source",
            "-fmacro-prefix-map=/build=/source",
            "-frandom-seed=l4091jkgi1",
            "-fzero-call-used-regs=used-gpr",
        ] {
            assert!(
                semantic_options(&[option.into()], "clang -cc1\n").unwrap().1.is_empty(),
                "{option}"
            );
        }
        for option in [
            "-fzero-call-used-regs=unknown",
            "-ffile-prefix-map=missing",
            "-frandom-seed=",
            "-fpack-struct=1",
            "-fnon-call-exceptions",
            "-funknown-semantics",
            "-mabi=elfv2",
            "-mabi=lp64",
            "-mregparm=3",
            "-mrtd",
        ] {
            assert_eq!(semantic_options(&[option.into()], "clang -cc1\n").unwrap().1, [option]);
        }
    }

    /// Replay every snapshot in the requested dialect rather than libclang's default dialect,
    /// including refusing an invalid standard instead of silently tokenizing it as GNU C17.
    #[test]
    fn snapshot_tokenization_preserves_language_arguments() {
        let _lock = SCANNER_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scanner = MacroScanner::new().unwrap();
        let snapshot = "#define DIALECT(value) (restrict + (value))\n";
        for (standard, expected) in [("c89", TokenKind::Identifier), ("c99", TokenKind::Keyword)] {
            let arguments = [format!("-std={standard}"), "-pedantic-errors".into()];
            let definitions = tokenize_snapshot(&scanner, snapshot, &arguments).unwrap();
            let token =
                definitions[0].tokens.iter().find(|token| token.spelling == "restrict").unwrap();
            assert_eq!(token.kind, expected, "{standard} token must follow its keyword set");
        }
        assert!(tokenize_snapshot(&scanner, snapshot, &["-std=not-a-c-standard".into()]).is_err());
    }

    /// Scrub driver-only option edits in an isolated child process, proving they cannot change enum
    /// layout between a recorded libclang profile and a native compiler witness.
    #[test]
    fn driver_override_environment_cannot_change_enum_layout() {
        /// Mark only this owned subprocess so its inherited driver override does not touch sibling tests.
        const CHILD: &str = "PGRX_C_MACROS_OVERRIDE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _lock = SCANNER_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let scanner = MacroScanner::new().unwrap();
            let selection = find_compiler(None, None, &clang::get_version()).unwrap();
            let args = driver_arguments(&[], &["-fsyntax-only", "-"], None);
            run_compiler_with_input(&selection.executable, &args,
                Some("enum Probe { ZERO };\n_Static_assert(sizeof(enum Probe) == sizeof(int), \"driver override must not shorten enum\");\n".into()), None).unwrap();
            drop(scanner);
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "frontend::tests::driver_override_environment_cannot_change_enum_layout",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("CCC_OVERRIDE_OPTIONS", "+-fshort-enums")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Exercise driver preference and change-sensitive filesystem searches with isolated synthetic
    /// executables.
    #[cfg(unix)]
    mod compiler_selection {
        use super::*;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        /// Give compiler-selection tests unique owned temporary directory names.
        static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

        /// Checks creating an adjacent compiler invalidates the previous path selection.
        #[test]
        fn creating_an_adjacent_compiler_invalidates_the_previous_path_selection() {
            let fixture = Fixture::new();
            let adjacent = fixture.0.join("runtime/bin/clang");
            fs::create_dir_all(adjacent.parent().unwrap()).unwrap();
            let roots = [
                fixture.0.join("early/bin"),
                fixture.0.join("chosen/bin"),
                fixture.0.join("unused/bin"),
            ];
            for root in &roots {
                fs::create_dir_all(root).unwrap();
            }
            let path_compiler = roots[1].join("clang-21");
            compiler(&path_compiler, 21);
            let selection = select_compiler(None, None, Some(&adjacent), 21, &roots).unwrap();
            assert_eq!(selection.executable, path_compiler);
            assert_eq!(
                selection
                    .search
                    .files
                    .intersection(&BTreeSet::from([
                        roots[0].join("clang-21"),
                        roots[1].join("clang-21")
                    ]))
                    .cloned()
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([roots[0].join("clang-21"), roots[1].join("clang-21")])
            );
            let inputs = build_inputs(&[], "", BTreeSet::new(), &selection.search).unwrap();
            assert!(inputs.files.contains(&adjacent));
            assert_eq!(inputs.fingerprints[&adjacent], None);
            assert!(inputs.fingerprints[&path_compiler].is_some());
            assert!(!inputs.executable_search_directories.contains(&roots[2]));

            compiler(&adjacent, 21);
            let selection = select_compiler(None, None, Some(&adjacent), 21, &roots).unwrap();
            assert_eq!(selection.executable, adjacent);
            assert!(
                !selection.search.searched_path,
                "a matching adjacent tool needs no PATH search"
            );
            assert!(selection.search.files.contains(&adjacent));
            assert!(!selection.search.files.contains(&path_compiler));
        }

        /// Checks replacing a rejected configured compiler changes preference and keeps aliases.
        #[test]
        fn replacing_a_rejected_configured_compiler_changes_preference_and_keeps_aliases() {
            let fixture = Fixture::new();
            let actual = fixture.0.join("configured-clang");
            let configured = fixture.0.join("configured-alias");
            let adjacent = fixture.0.join("adjacent-clang");
            compiler(&actual, 19);
            std::os::unix::fs::symlink(&actual, &configured).unwrap();
            compiler(&adjacent, 21);
            let selection =
                select_compiler(None, Some(&configured), Some(&adjacent), 21, &[]).unwrap();
            assert_eq!(selection.executable, adjacent);
            assert!(selection.search.files.contains(&configured));
            assert!(selection.search.files.contains(&actual.canonicalize().unwrap()));
            let inputs = build_inputs(&[], "", BTreeSet::new(), &selection.search).unwrap();
            let rejected_identity = inputs.fingerprints[&configured].clone();
            assert!(rejected_identity.is_some());

            compiler(&actual, 21);
            let selection =
                select_compiler(None, Some(&configured), Some(&adjacent), 21, &[]).unwrap();
            assert_eq!(selection.executable, configured, "replay must retain the requested alias");
            assert!(
                !selection.search.files.contains(&adjacent),
                "lower-priority tools were not examined"
            );
            let inputs = build_inputs(&[], "", BTreeSet::new(), &selection.search).unwrap();
            assert_ne!(inputs.fingerprints[&configured], rejected_identity);
        }

        /// Checks a killed version query fails the lookup instead of selecting a lower-preference
        /// compiler.
        #[test]
        fn killed_version_queries_fail_instead_of_selecting_a_fallback() {
            let fixture = Fixture::new();
            let configured = fixture.0.join("configured-clang");
            let adjacent = fixture.0.join("adjacent-clang");
            script(&configured, "kill -KILL $$");
            compiler(&adjacent, 21);
            let Err(FrontendError::WithInputs { error, inputs }) =
                select_compiler(None, Some(&configured), Some(&adjacent), 21, &[])
            else {
                panic!("a killed configured compiler must not yield to the adjacent one");
            };
            assert!(matches!(*error, FrontendError::CompilerTerminated { .. }), "{error}");
            assert!(inputs.fingerprints[&configured].is_some());
        }

        /// Checks bare configured names keep path precedence and explicit failures stay strict.
        #[test]
        fn bare_configured_names_keep_path_precedence_and_explicit_failures_stay_strict() {
            let fixture = Fixture::new();
            let roots = [fixture.0.join("first"), fixture.0.join("later")];
            for root in &roots {
                fs::create_dir(root).unwrap();
            }
            let first = roots[0].join("configured-clang");
            let later = roots[1].join("configured-clang");
            let adjacent = fixture.0.join("adjacent-clang");
            compiler(&first, 19);
            compiler(&later, 21);
            compiler(&adjacent, 21);
            let hint = Path::new("configured-clang");
            let selection = select_compiler(None, Some(hint), Some(&adjacent), 21, &roots).unwrap();
            assert_eq!(selection.executable, adjacent);
            assert!(selection.search.files.contains(&first));
            assert!(!selection.search.files.contains(&later));
            assert!(selection.search.searched_path);

            compiler(&first, 21);
            let selection = select_compiler(None, Some(hint), Some(&adjacent), 21, &roots).unwrap();
            assert_eq!(selection.executable, first);
            assert!(selection.search.searched_path);
            let missing = fixture.0.join("missing-explicit-clang");
            assert!(matches!(
                select_compiler(Some(&missing), Some(hint), Some(&adjacent), 21, &roots),
                Err(FrontendError::WithInputs { error, .. })
                    if matches!(*error, FrontendError::CompilerUnavailable(_))
            ));
        }

        /// The search list comes from the driver given, under the caller's target arguments.
        /// Quoted-include directories are not system directories, framework directories keep
        /// their kind, and a driver that reports no complete list or loads a configuration file
        /// is refused.
        #[test]
        fn system_includes_come_from_the_given_driver_and_target() {
            let fixture = Fixture::new();
            let driver = fixture.0.join("clang");
            script(&driver, SEARCH_LIST_DRIVER);
            let directories =
                driver_system_includes(&driver, &["--target=aarch64-unknown-linux-gnu".into()])
                    .unwrap();
            assert_eq!(
                directories,
                [
                    SystemIncludeDirectory {
                        path: "/fake/aarch64-unknown-linux-gnu/include".into(),
                        framework: false
                    },
                    SystemIncludeDirectory { path: "/fake/Frameworks".into(), framework: true },
                ]
            );
            script(&driver, "printf '%s\\n' '#include <...> search starts here:' ' /fake' >&2");
            assert!(matches!(
                driver_system_includes(&driver, &[]),
                Err(FrontendError::Output(message)) if message.contains("search list")
            ));
            script(&driver, "echo 'Configuration file: /etc/clang/clang.cfg' >&2");
            assert!(matches!(
                driver_system_includes(&driver, &[]),
                Err(FrontendError::Environment(message)) if message.contains("clang.cfg")
            ));
        }

        /// A synthetic driver body that reports its search list for the `--target` it receives.
        const SEARCH_LIST_DRIVER: &str = r#"for argument; do
    case "$argument" in --target=*) target=${argument#--target=} ;; esac
done
cat >/dev/null
printf '%s\n' '#include "..." search starts here:' ' /fake/quoted' \
    '#include <...> search starts here:' " /fake/${target:-host}/include" \
    ' /fake/Frameworks (framework directory)' 'End of search list.' >&2"#;

        /// A refused lookup retains the candidates it examined, so a caller that caches the
        /// refusal can observe the later creation of a missing compiler.
        #[test]
        fn refused_lookups_retain_their_examined_candidates() {
            let fixture = Fixture::new();
            let adjacent = fixture.0.join("runtime/bin/clang");
            fs::create_dir_all(adjacent.parent().unwrap()).unwrap();
            let roots = [fixture.0.join("first/bin"), fixture.0.join("second/bin")];
            for root in &roots {
                fs::create_dir_all(root).unwrap();
            }
            let rejected = roots[1].join("clang");
            compiler(&rejected, 19);
            let Err(FrontendError::WithInputs { error, inputs }) =
                select_compiler(None, None, Some(&adjacent), 21, &roots)
            else {
                panic!("no candidate matches libclang 21");
            };
            assert!(matches!(*error, FrontendError::CompilerUnavailable(_)));
            let missing = roots[1].join("clang-21");
            assert_eq!(inputs.fingerprints[&adjacent], None);
            assert_eq!(inputs.fingerprints[&roots[0].join("clang-21")], None);
            assert_eq!(inputs.fingerprints[&missing], None);
            assert!(inputs.fingerprints[&rejected].is_some(), "rejected tools are inputs too");
            assert!(inputs.environment.contains_key("PATH"));

            let Err(FrontendError::WithInputs { error, inputs }) =
                select_compiler(Some(&missing), None, Some(&adjacent), 21, &roots)
            else {
                panic!("a missing explicit compiler is unavailable");
            };
            assert!(matches!(*error, FrontendError::CompilerUnavailable(_)));
            assert_eq!(inputs.fingerprints[&missing], None);
            assert!(!inputs.environment.contains_key("PATH"), "absolute hints skip PATH");

            compiler(&missing, 21);
            let selection = select_compiler(None, None, Some(&adjacent), 21, &roots).unwrap();
            assert_eq!(selection.executable, missing);
            let FrontendError::WithInputs { inputs, .. } =
                selection.search.track(FrontendError::Output("a later phase failed".into()))
            else {
                panic!("a recorded lookup accompanies later failures");
            };
            assert!(inputs.fingerprints[&missing].is_some(), "the selected compiler is an input");
            assert!(inputs.environment.contains_key("PATH"), "PATH selected the compiler");
        }

        /// Inspection failures after selection retain the lookup, so a caller that caches the
        /// failure can observe the repair or replacement of the selected compiler.
        #[test]
        fn failures_after_selection_retain_the_selected_compiler() {
            let _lock = SCANNER_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let scanner = MacroScanner::new().unwrap();
            let major = version_major(&clang::get_version()).unwrap();
            let fixture = Fixture::new();
            let header = fixture.0.join("probe.h");
            fs::write(&header, "#define PROBE 1\n").unwrap();
            let broken = fixture.0.join("broken-clang");
            script(&broken, "exit 3");
            let mismatched = fixture.0.join("mismatched-clang");
            compiler(&mismatched, major + 1);
            let partial = fixture.0.join("partial-clang");
            script(
                &partial,
                &format!(
                    "[ \"$1\" = --version ] || exit 3\nprintf '%s\\n' 'clang version {major}.0.0'"
                ),
            );
            for (selected, wrong_version) in
                [(&broken, false), (&mismatched, true), (&partial, false)]
            {
                let Err(FrontendError::WithInputs { error, inputs }) =
                    inspect(&scanner, &header, &[], Some(selected))
                else {
                    panic!("{} cannot inspect C", selected.display());
                };
                let expected = if wrong_version {
                    matches!(*error, FrontendError::Environment(_))
                } else {
                    matches!(*error, FrontendError::CompilerFailed { .. })
                };
                assert!(expected, "{}: {error}", selected.display());
                assert!(inputs.fingerprints[selected].is_some(), "{}", selected.display());
                assert!(!inputs.environment.contains_key("PATH"), "absolute hints skip PATH");
            }
        }

        /// A lookup whose candidates cannot be examined cannot be recorded either. The recording
        /// failure is returned without inputs, as documented on `inspect`, so a build that caches
        /// it is retried only by its fixed directives.
        #[test]
        fn unrecordable_lookups_return_the_recording_failure_without_inputs() {
            // Unix file names are limited to 255 bytes, so neither PATH candidate under this root
            // can be found or fingerprinted as absent.
            let root = std::env::temp_dir().join("x".repeat(300));
            let result = select_compiler(None, None, None, 21, std::slice::from_ref(&root));
            assert!(
                matches!(
                    &result,
                    Err(FrontendError::FileIo { path, .. }) if path.starts_with(&root)
                ),
                "{:?}",
                result.err()
            );
        }

        /// Checks replacing a direct directory hint keeps it distinct from path lookups.
        #[test]
        fn replacing_a_direct_directory_hint_keeps_it_distinct_from_path_lookups() {
            let fixture = Fixture::new();
            let actual = fixture.0.join("compiler-placeholder");
            let configured = fixture.0.join("configured-alias");
            let adjacent = fixture.0.join("adjacent-clang");
            fs::create_dir(&actual).unwrap();
            std::os::unix::fs::symlink(&actual, &configured).unwrap();
            compiler(&adjacent, 21);
            let selection =
                select_compiler(None, Some(&configured), Some(&adjacent), 21, &[]).unwrap();
            assert_eq!(selection.executable, adjacent);
            assert!(!selection.search.searched_path);
            let inputs = build_inputs(&[], "", BTreeSet::new(), &selection.search).unwrap();
            assert!(inputs.directories.contains(&configured));
            assert!(inputs.directories.contains(&actual.canonicalize().unwrap()));
            assert!(inputs.executable_search_directories.is_empty());
            assert!(
                !inputs.files.contains(&configured),
                "directory hints cannot be fingerprinted as files"
            );

            fs::remove_dir(&actual).unwrap();
            compiler(&actual, 21);
            let selection =
                select_compiler(None, Some(&configured), Some(&adjacent), 21, &[]).unwrap();
            assert_eq!(selection.executable, configured);
            assert!(selection.search.required_directories.is_empty());
            assert!(selection.search.files.contains(&configured));
            assert!(selection.search.files.contains(&actual.canonicalize().unwrap()));
        }

        /// Shared alias digests belong to one verification pass; changing equal-length bytes while
        /// restoring the mtime must still invalidate both the spelling and the physical input.
        #[test]
        fn alias_fingerprints_recheck_bytes_even_when_metadata_is_restored() {
            let fixture = Fixture::new();
            let file = fixture.0.join("physical-input");
            let alias = fixture.0.join("input-alias");
            fs::write(&file, "original").unwrap();
            std::os::unix::fs::symlink(&file, &alias).unwrap();
            let files = [file.clone(), alias.clone()];
            let before = fingerprint_files(&files).unwrap();
            let modified = fs::metadata(&file).unwrap().modified().unwrap();
            fs::write(&file, "modified").unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
            assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
            let after = fingerprint_files(&files).unwrap();
            assert_eq!(after[&file], after[&alias]);
            assert_ne!(before[&file], after[&file]);
        }

        /// Absolute overrides neither watch PATH roots nor record PATH as an input, while fallback
        /// lookup records exactly the attempted executable files, including absent predecessors.
        #[test]
        fn absolute_overrides_and_path_candidates_have_narrow_rebuild_inputs() {
            let fixture = Fixture::new();
            let compiler_path = fixture.0.join("exact-clang");
            compiler(&compiler_path, 21);
            let roots = [fixture.0.join("unused-root")];
            let selection = select_compiler(Some(&compiler_path), None, None, 21, &roots).unwrap();
            let inputs = build_inputs(&[], "", BTreeSet::new(), &selection.search).unwrap();
            assert!(!inputs.environment.contains_key("PATH"));
            assert!(inputs.executable_search_directories.is_empty());
            assert!(inputs.directories.is_empty());
        }

        /// Like a shell lookup, PATH entries that are regular files or unsearchable directories
        /// cannot supply a driver and must not abort inspection when a later entry matches.
        #[test]
        fn unusable_path_entries_are_skipped_like_shell_lookup() {
            let fixture = Fixture::new();
            let file_root = fixture.0.join("not-a-directory");
            fs::write(&file_root, "").unwrap();
            let locked = fixture.0.join("locked");
            let locked_root = locked.join("bin");
            fs::create_dir_all(&locked_root).unwrap();
            let chosen = fixture.0.join("chosen");
            fs::create_dir(&chosen).unwrap();
            let path_compiler = chosen.join("clang-21");
            compiler(&path_compiler, 21);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // A privileged test process can still search the locked directory.
            let denied = fs::metadata(&locked_root)
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
            let roots = [file_root.clone(), locked_root.clone(), chosen];
            let result = select_compiler(None, None, None, 21, &roots).and_then(|selection| {
                let executable = selection.executable.clone();
                build_inputs(&[], "", BTreeSet::new(), &selection.search)
                    .map(|inputs| (executable, inputs))
            });
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            let (executable, inputs) = result.unwrap();
            assert_eq!(executable, path_compiler);
            assert_eq!(inputs.fingerprints[&file_root.join("clang-21")], None);
            if denied {
                assert!(!inputs.files.contains(&locked_root.join("clang-21")));
            }
        }

        /// Create a synthetic executable whose version response exercises driver preference and
        /// invalidation without invoking Clang.
        fn compiler(path: &Path, major: u32) {
            script(path, &format!("printf '%s\\n' 'clang version {major}.0.0'"));
        }

        /// Create a synthetic executable shell script with the given body.
        fn script(path: &Path, body: &str) {
            crate::test_script::write_script(path, &format!("#!/bin/sh\n{body}\n"));
        }

        /// Own an isolated synthetic compiler directory for preference and rebuild-invalidation
        /// tests.
        struct Fixture(
            /// The isolated synthetic compiler directory owned by this test fixture.
            PathBuf,
        );

        /// Create uniquely owned synthetic tool trees for driver-selection regression tests.
        impl Fixture {
            /// Create a uniquely owned compiler-selection fixture directory so tests do not alter
            /// configured installations.
            fn new() -> Self {
                let number = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
                for attempt in 0..64 {
                    let path = std::env::temp_dir().join(format!(
                        "pgrx-compiler-choice-{}-{number}-{attempt}",
                        std::process::id()
                    ));
                    match fs::create_dir(&path) {
                        Ok(()) => return Self(path),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(error) => panic!("could not create compiler fixture: {error}"),
                    }
                }
                panic!("could not reserve a compiler fixture directory");
            }
        }

        /// Release resources owned by Fixture even when a compiler or proof phase exits early.
        impl Drop for Fixture {
            /// Remove only the synthetic compiler directory owned by this fixture.
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    /// Checks compiler target facts cannot be forged by macro options.
    #[test]
    fn compiler_target_facts_cannot_be_forged_by_macro_options() {
        for arguments in [
            vec!["-D__BYTE_ORDER__=__ORDER_BIG_ENDIAN__"],
            vec!["-D", "__STDC_VERSION__=202311L"],
            vec!["-U__CHAR_UNSIGNED__"],
            vec!["-D__ARM_PCS_VFP=1"],
            vec!["-U__ARM_PCS"],
            vec!["-D__ARM_EABI__=1"],
            vec!["-D_CALL_ELF=2"],
            vec!["-U__riscv_float_abi_double"],
            vec!["-U", "__SIZEOF_POINTER__"],
            vec!["-D__INT_MAX__(x)=x"],
            vec!["-D__UINT64_TYPE__=unsigned_char"],
            vec!["-D__pgrx_c_int=forged"],
            vec!["-D__FLT_EVAL_METHOD__=0"],
            vec!["-U__FLT_EVAL_METHOD__"],
            vec!["-D__FLT_RADIX__=10"],
            vec!["-D__DBL_MANT_DIG__=64"],
            vec!["-U__LDBL_HAS_INFINITY__"],
            vec!["-D__FAST_MATH__"],
            vec!["-D__FINITE_MATH_ONLY__=0"],
            vec!["-Wp,-D__FLT_EVAL_METHOD__=0"],
            vec!["-Wp,-D__STDC_VERSION__=202311L"],
            vec!["-Wp,-D__BYTE_ORDER__=__ORDER_BIG_ENDIAN__"],
            vec!["-Xclang=-D", "-Xclang=__STDC_VERSION__=202311L"],
            vec!["-Xpreprocessor=-D__BYTE_ORDER__=__ORDER_BIG_ENDIAN__"],
            vec!["--config=/tmp/analysis.cfg"],
            vec!["--config", "/tmp/analysis.cfg"],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                matches!(validate_arguments(&arguments), Err(FrontendError::Arguments(_))),
                "{arguments:?}"
            );
        }
        validate_arguments(&[
            "-DUSER_FLAG=1".into(),
            "-UUSER_FLAG".into(),
            "-funsigned-char".into(),
            "-std=c11".into(),
        ])
        .unwrap();
    }

    /// Clang copies -D/-U operands into its predefines buffer without trimming the name, so
    /// leading whitespace, a line break, or an alias spelling must not bypass protected facts.
    #[test]
    fn protected_fact_overrides_require_plain_macro_names() {
        for arguments in [
            vec!["-D __ARM_PCS_VFP=1"],
            vec!["-D", " __ARM_PCS_VFP=1"],
            vec!["-D\t__BYTE_ORDER__=__ORDER_BIG_ENDIAN__"],
            vec!["-U __ARM_PCS"],
            vec!["-DX\n#define __ARM_PCS_VFP=1"],
            vec!["-UX\n#define __ARM_PCS_VFP 1"],
            vec!["-DF(a\n#define __ARM_PCS_VFP 1\n)=1"],
            vec!["-DY=1\r#define Z 2"],
            vec!["-D", ""],
            vec!["-D1X=2"],
            vec!["-UNAME=1"],
            vec!["--define-macro=__ARM_PCS_VFP=1"],
            vec!["--define-macro", "__ARM_PCS_VFP=1"],
            vec!["--undefine-macro=__ARM_PCS"],
            vec!["--undefine-macro", "__ARM_PCS"],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                matches!(validate_arguments(&arguments), Err(FrontendError::Arguments(_))),
                "{arguments:?}"
            );
        }
        for forwarded in ["-Wp,-D __ARM_PCS_VFP=1", "-Wp,-D, _CALL_ELF=2"] {
            assert!(prepare_arguments(&[forwarded.to_owned()]).is_err(), "{forwarded}");
        }
        validate_arguments(&[
            "-DF(x)=((x) + 1)".into(),
            "-DVALUE=a b".into(),
            "-D_FORTIFY_SOURCE=2".into(),
            "-D".into(),
            "SEPARATE".into(),
        ])
        .unwrap();
    }

    /// Preserve a cross GCC driver's name as one option value while rejecting missing operands,
    /// embedded NUL bytes, and unrelated extra inputs.
    #[test]
    fn cross_gcc_driver_names_are_option_values_not_analysis_inputs() {
        validate_arguments(&[
            "-target".into(),
            "aarch64-unknown-linux-gnu".into(),
            "-ccc-gcc-name".into(),
            "aarch64-linux-gnu-gcc".into(),
        ])
        .unwrap();
        for arguments in [
            vec!["-ccc-gcc-name"],
            vec!["-ccc-gcc-name", "aarch64-linux-gnu-gcc\0"],
            vec!["-ccc-gcc-name", "aarch64-linux-gnu-gcc", "extra.c"],
        ] {
            let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                matches!(validate_arguments(&arguments), Err(FrontendError::Arguments(_))),
                "{arguments:?}"
            );
        }
    }

    /// Automatically loaded driver configuration is rejected, and the refusal names the
    /// settings that turn default configuration files off.
    #[test]
    fn automatically_loaded_driver_configuration_is_rejected() {
        let error = validate_driver_configuration(
            "clang version 21.0.0\nConfiguration file: /etc/clang/21/x86_64-unknown-linux-gnu-clang.cfg\n",
        )
        .unwrap_err();
        assert!(matches!(error, FrontendError::Environment(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "incompatible compiler environment: automatic Clang configuration is unsupported for \
             reproducible analysis: Configuration file: /etc/clang/21/x86_64-unknown-linux-gnu-clang.cfg; \
             set CLANG_NO_DEFAULT_CONFIG=1 or pass --no-default-config to analyze without default \
             configuration files"
        );
        validate_driver_configuration("clang version 21.0.0\nTarget: x86_64-linux-gnu\n").unwrap();
    }
}
