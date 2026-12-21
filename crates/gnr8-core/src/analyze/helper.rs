//! Subprocess driver for the `goextract` Go helper (CONTEXT D-02/D-03).
//!
//! Runs a cached `goextract <target_dir>` build from the `goextract` module directory, capturing
//! stdout/stderr/exit status, and deserializes stdout into [`facts::GoFacts`].
//! Every failure mode maps to a typed [`CoreError`] and is propagated with `?` —
//! there is no `unwrap`/`expect`/`panic` here, so a missing toolchain or malformed
//! output never crashes the library (GO-06 / RUST-04 / Pitfall 6).
//!
//! Security (threat T-02-01): `target_dir` is passed as a DISCRETE `Command`
//! argument, never interpolated into a shell string — there is no `sh -c`.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use cap_std::fs::Dir;

use crate::analyze::facts;
use crate::manifest::{blake3_hex, blake3_open_file};
use crate::store::{self, Store};
use crate::CoreError;

/// The directory of the `goextract` Go module, resolved relative to this crate's
/// manifest dir (single source of truth for the path). Mirrors how the contract
/// tests resolve `FIXTURE_DIR` (see `crates/gnr8-core/tests/snapshot_graph.rs`).
pub(crate) fn goextract_dir() -> Result<PathBuf, CoreError> {
    Ok(sidecar_root()?.join("goextract"))
}

/// The repo root that HOLDS the `pyextract/` Python package, resolved relative to this crate's
/// manifest dir (single source of truth for the path). The invocation is `python3 -m pyextract`, so
/// the subprocess runs from the dir that CONTAINS `pyextract/` (the repo root), not from inside it —
/// this is the deliberate analog of [`goextract_dir`] one level up. Carries the v1 compile-time-path
/// debt forward without deepening it (CONTEXT decision; RESEARCH A6).
pub(crate) fn pyextract_dir() -> Result<PathBuf, CoreError> {
    sidecar_root()
}

/// The directory of the `tsextract` Node sidecar (it HOLDS `index.js` + `node_modules`), resolved
/// relative to this crate's manifest dir (single source of truth for the path). The invocation is
/// `node index.js <target_dir>`, so the subprocess runs from inside `tsextract/` — exactly the
/// goextract analog one level down (`<root>/tsextract`), NOT the repo root used by [`pyextract_dir`]
/// (which runs `python3 -m pyextract`). Carries the v1 compile-time-path debt forward without
/// deepening it (CONTEXT decision; RESEARCH A6).
pub(crate) fn tsextract_dir() -> Result<PathBuf, CoreError> {
    Ok(sidecar_root()?.join("tsextract"))
}

fn sidecar_root() -> Result<PathBuf, CoreError> {
    crate::resource::resource_dir()
}

/// Resolve `target_dir` to a CANONICAL absolute path.
///
/// Two reasons (both load-bearing for correctness + determinism, GRAPH-02):
/// 1. The helper subprocess runs with `current_dir(goextract_dir())`, so a RELATIVE `target_dir`
///    (e.g. `fixtures/goalservice` typed at the repo root) would otherwise be interpreted relative to
///    `goextract/` and fail. Absolutizing against the caller's cwd makes relative inspect paths work.
/// 2. The helper emits CANONICAL absolute file paths in spans/diagnostics (Go resolves `..` and
///    symlinks). For `from_facts`/`collect` to strip that prefix, the module root we hand them must be
///    canonical too — otherwise a root like `<manifest>/../../fixtures/goalservice` (the contract
///    tests') would not prefix-match and the machine-absolute path would leak into the snapshot.
///
/// A missing or unreadable target is rejected here with the original path in the diagnostic. It is
/// never reinterpreted relative to a helper working directory.
pub(crate) fn resolve_target(target_dir: &str) -> Result<String, CoreError> {
    let path = std::path::Path::new(target_dir);
    let canonical = std::fs::canonicalize(path).map_err(|source| CoreError::Config {
        message: format!(
            "target directory '{}' is missing or unreadable: {source}",
            path.display()
        ),
    })?;
    if !canonical.is_dir() {
        return Err(CoreError::Config {
            message: format!("target directory '{}' is not a directory", path.display()),
        });
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// Everything that decides what a Go extraction reports, resolved once per run.
///
/// The two facts are not the same, and conflating them is what let a broken extraction be
/// cached and reported as up to date (issue #67):
///
/// - `toolchain` is what the `go` command answers inside the analyzed module. It decides which
///   files `go list` selects and what stdlib type information comes back.
/// - `binary_hash` identifies the compiled helper that will run. Its `go/types` decides which
///   language versions it can type-check at all, and that is NOT recoverable from `go env`:
///   under `GOTOOLCHAIN=auto`, `go env GOVERSION` reports the version the module SELECTS, which
///   is identical whether the `go` on `PATH` is that version or an older one auto-switching to
///   it. Hashing the binary names the artifact instead of predicting it.
///
/// One value, resolved once, used for both the cache key and the extraction — so the key can
/// never describe a different helper than the one that produced the facts (AGENTS.md rule 3).
pub(crate) struct ExtractorIdentity {
    /// The analyzed module's `go env -json` reading (version, target OS/arch/features,
    /// normalized `GOFLAGS`, `GOEXPERIMENT`, `GOFIPS140`, `GO111MODULE`, `CGO_ENABLED`, and
    /// `GOTOOLCHAIN`).
    toolchain: GoToolchain,
    /// The resolved absolute path of the compiled helper that will run.
    binary: PathBuf,
    /// Verified byte length of that binary.
    binary_len: u64,
    /// blake3 of that binary's bytes.
    binary_hash: String,
    /// Helper cache directory key (used if a non-executable Store requires staging the exact
    /// verified bytes into the private local temp cache).
    cache_key: String,
    /// Pinned capability handle for the verified Store helper directory when `binary` resides in
    /// `Store`, so recovery from a `noexec`/LSM execution denial copies the exact verified Store
    /// artifact without re-resolving paths or rebuilding.
    store_dir: Option<Dir>,
}

impl ExtractorIdentity {
    /// The compiled helper's content hash — the cache-key fact for "what will extract".
    pub(crate) fn binary_hash(&self) -> &str {
        &self.binary_hash
    }

    /// The analyzed module's full `go env` reading — the cache-key fact for "how it will run".
    pub(crate) fn module_toolchain(&self) -> &str {
        &self.toolchain.identity
    }

    /// The target toolchain's `GOROOT` reading from `go env -json`.
    pub(crate) fn goroot(&self) -> &str {
        &self.toolchain.goroot
    }

    /// The target toolchain's `GOMODCACHE` reading from `go env -json`.
    pub(crate) fn gomodcache(&self) -> &str {
        &self.toolchain.gomodcache
    }

    /// The analyzed module's effective `go env GOWORK` reading (empty or `"off"` when no Go
    /// workspace is active; otherwise the workspace file path).
    pub(crate) fn gowork(&self) -> &str {
        &self.toolchain.gowork
    }

    /// The analyzed module's effective `go env GOMOD` reading when probed from a real Go toolchain
    /// (`None` for synthetic unit-test identities without a toolchain).
    pub(crate) fn gomod(&self) -> Option<&str> {
        self.toolchain.gomod.as_deref()
    }

    /// Whether the analyzed module's effective `GOFLAGS` configures an external input/remapping
    /// flag (`-overlay`, `-modfile`, `-toolexec`, `-C`) or malformed quoting whose surface cannot
    /// be bounded by the module tree.
    pub(crate) fn has_uncacheable_goflags(&self) -> bool {
        self.toolchain.has_uncacheable_goflags
    }

    /// Whether the analyzed module's effective cgo / C-compiler environment (from env or `GOENV`)
    /// configures non-default flags or compiler commands (such as `CGO_CFLAGS=-include ...`,
    /// `CC="gcc -include ..."`, `CGO_CPPFLAGS`, `PKG_CONFIG`, or `CPATH`/`C_INCLUDE_PATH`) while
    /// `CGO_ENABLED != "0"`.
    pub(crate) fn has_uncacheable_cgo_env(&self) -> bool {
        self.toolchain.has_uncacheable_cgo_env
    }

    /// Content digest (BLAKE3 hex) of the verified native `go` executable (`GOROOT/bin/go`) that
    /// answered the toolchain probe, hashed into Go source-analysis cache keys and revalidated
    /// across extraction.
    pub(crate) fn go_binary_digest(&self) -> &str {
        &self.toolchain.go_binary_digest
    }

    /// Re-probe `go env -json` for `target_dir` under `pin` and confirm that the pinned `GOENV`
    /// state reproduces the exact toolchain reading and verified `go` binary recorded before
    /// extraction.
    fn matches_pinned_env(&self, target_dir: &str, pin: &TempGoEnvPin) -> bool {
        let Ok(after) = go_toolchain_with_pin("go", target_dir, Some(pin)) else {
            return false;
        };
        after.version == self.toolchain.version
            && after.selection == self.toolchain.selection
            && after.identity == self.toolchain.identity
            && after.goroot == self.toolchain.goroot
            && after.gomodcache == self.toolchain.gomodcache
            && after.gowork == self.toolchain.gowork
            && after.gomod == self.toolchain.gomod
            && after.go_binary_digest == self.toolchain.go_binary_digest
            && !after.has_uncacheable_goflags
            && !after.has_uncacheable_cgo_env
    }

    /// Build an identity from literal values, without a toolchain or a compiled binary.
    ///
    /// The cache key is a pure function of these two strings and the analyzed tree, so a test
    /// that varies them proves exactly what a real extractor or toolchain change does — and
    /// proves it on a machine with no `go` at all.
    #[cfg(test)]
    pub(crate) fn for_test(binary_hash: &str, module_toolchain: &str) -> Self {
        Self::for_test_with_env(binary_hash, module_toolchain, "", false)
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_env(
        binary_hash: &str,
        module_toolchain: &str,
        gowork: &str,
        has_uncacheable_goflags: bool,
    ) -> Self {
        Self::for_test_with_guards(
            binary_hash,
            module_toolchain,
            gowork,
            has_uncacheable_goflags,
            false,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_guards(
        binary_hash: &str,
        module_toolchain: &str,
        gowork: &str,
        has_uncacheable_goflags: bool,
        has_uncacheable_cgo_env: bool,
        gomod: Option<&str>,
    ) -> Self {
        Self {
            toolchain: GoToolchain {
                version: module_toolchain
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                selection: "auto".to_string(),
                host_os: String::new(),
                host_arch: String::new(),
                target_os: String::new(),
                target_arch: String::new(),
                cgo_enabled: String::new(),
                raw_goflags: String::new(),
                identity: module_toolchain.to_string(),
                helper_identity: module_toolchain.to_string(),
                helper_download_env: Vec::new(),
                goroot: String::new(),
                gomodcache: String::new(),
                gowork: gowork.to_string(),
                gomod: gomod.map(str::to_string),
                has_uncacheable_goflags,
                has_uncacheable_cgo_env,
                goenv: std::ffi::OsString::new(),
                goenv_snapshot: GoEnvSnapshot::Off,
                go_binary_digest: String::new(),
            },
            binary: PathBuf::new(),
            binary_len: 0,
            binary_hash: binary_hash.to_string(),
            cache_key: String::new(),
            store_dir: None,
        }
    }
}

/// Resolve the extractor identity for `target_dir`, building the helper if it is not cached.
///
/// # Errors
///
/// - [`CoreError::GoToolchainMissing`] if the `go` binary cannot be spawned.
/// - [`CoreError::Config`] if Go blocks opening a non-regular special file (such as a FIFO).
/// - [`CoreError::HelperExit`] if `go env` or the helper build exits non-zero.
/// - [`CoreError::Io`] if the helper source or the built binary cannot be read.
pub(crate) fn goextract_identity(
    target_dir: &str,
    store: Option<&Store>,
) -> Result<ExtractorIdentity, CoreError> {
    let toolchain = go_toolchain("go", target_dir)?;
    let helper = goextract_binary("go", &toolchain, store)?;
    Ok(ExtractorIdentity {
        toolchain,
        binary: helper.path,
        binary_len: helper.len,
        binary_hash: helper.hash,
        cache_key: helper.cache_key,
        store_dir: helper.store_dir,
    })
}

/// One verified local Go source file digest emitted by `goextract --include-loaded-modules`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedLocalFileDigest {
    pub(crate) path: String,
    pub(crate) sha256: String,
}

/// Parsed output from `goextract`, keeping cache-validation closure metadata host-private while
/// preserving the public [`facts::GoFacts`] struct surface unchanged.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct GoExtractOutput {
    pub(crate) facts: facts::GoFacts,
    pub(crate) loaded_modules: Vec<String>,
    pub(crate) loaded_package_dirs: Vec<String>,
    pub(crate) loaded_route_root_dirs: Vec<String>,
    pub(crate) loaded_schema_root_dirs: Vec<String>,
    pub(crate) loaded_goroot_rel_dirs: Vec<String>,
    pub(crate) loaded_gomodcache_rel_dirs: Vec<String>,
    pub(crate) loaded_gomodcache_meta_rel_paths: Vec<String>,
    pub(crate) loaded_gomodcache_shadow_rel_paths: Vec<String>,
    pub(crate) loaded_external_deps_digest: String,
    pub(crate) loaded_parsed_local_files: Vec<ParsedLocalFileDigest>,
    pub(crate) loaded_package_paths: Vec<String>,
    pub(crate) loaded_has_cgo: bool,
    pub(crate) loaded_has_embed: bool,
    pub(crate) loaded_has_adjusted_positions: bool,
    pub(crate) env_bracket_valid: bool,
}

/// Host-private wire mirror for `goextract --include-loaded-modules` stdout.
///
/// Mirrors [`facts::GoFacts`] plus the cache-closure fields requested by the host while
/// preserving `#[serde(deny_unknown_fields)]` and zero-DOM single-pass deserialization.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GoExtractWire {
    module: String,
    #[serde(default)]
    extractor_toolchain: String,
    #[serde(default)]
    loaded_modules: Vec<String>,
    #[serde(default)]
    loaded_package_dirs: Vec<String>,
    #[serde(default)]
    loaded_route_root_dirs: Vec<String>,
    #[serde(default)]
    loaded_schema_root_dirs: Vec<String>,
    #[serde(default)]
    loaded_goroot_rel_dirs: Vec<String>,
    #[serde(default)]
    loaded_gomodcache_rel_dirs: Vec<String>,
    #[serde(default)]
    loaded_gomodcache_meta_rel_paths: Vec<String>,
    #[serde(default)]
    loaded_gomodcache_shadow_rel_paths: Vec<String>,
    #[serde(default)]
    loaded_external_deps_digest: String,
    #[serde(default)]
    loaded_parsed_local_files: Vec<ParsedLocalFileDigest>,
    #[serde(default)]
    loaded_package_paths: Vec<String>,
    #[serde(default)]
    loaded_has_cgo: bool,
    #[serde(default)]
    loaded_has_embed: bool,
    #[serde(default)]
    loaded_has_adjusted_positions: bool,
    routes: Vec<facts::RouteFact>,
    schemas: Vec<facts::SchemaFact>,
    diagnostics: Vec<facts::DiagnosticFact>,
}

impl From<GoExtractWire> for GoExtractOutput {
    fn from(wire: GoExtractWire) -> Self {
        Self {
            facts: facts::GoFacts {
                module: wire.module,
                extractor_toolchain: wire.extractor_toolchain,
                routes: wire.routes,
                schemas: wire.schemas,
                diagnostics: wire.diagnostics,
            },
            loaded_modules: wire.loaded_modules,
            loaded_package_dirs: wire.loaded_package_dirs,
            loaded_route_root_dirs: wire.loaded_route_root_dirs,
            loaded_schema_root_dirs: wire.loaded_schema_root_dirs,
            loaded_goroot_rel_dirs: wire.loaded_goroot_rel_dirs,
            loaded_gomodcache_rel_dirs: wire.loaded_gomodcache_rel_dirs,
            loaded_gomodcache_meta_rel_paths: wire.loaded_gomodcache_meta_rel_paths,
            loaded_gomodcache_shadow_rel_paths: wire.loaded_gomodcache_shadow_rel_paths,
            loaded_external_deps_digest: wire.loaded_external_deps_digest,
            loaded_parsed_local_files: wire.loaded_parsed_local_files,
            loaded_package_paths: wire.loaded_package_paths,
            loaded_has_cgo: wire.loaded_has_cgo,
            loaded_has_embed: wire.loaded_has_embed,
            loaded_has_adjusted_positions: wire.loaded_has_adjusted_positions,
            env_bracket_valid: false,
        }
    }
}

/// RAII pin for `GOENV` during a single `goextract` run so concurrent edits to the user's `GOENV`
/// file cannot shift the effective Go environment between the identity probe and `go list`.
struct TempGoEnvPin {
    env_value: Option<std::ffi::OsString>,
    temp_file: Option<PathBuf>,
}

impl TempGoEnvPin {
    fn from_snapshot(snapshot: &GoEnvSnapshot) -> Self {
        match snapshot {
            GoEnvSnapshot::Off => Self {
                env_value: Some(std::ffi::OsString::from("off")),
                temp_file: None,
            },
            GoEnvSnapshot::Bytes(bytes) => {
                if let Some(path) = write_private_temp_goenv(bytes) {
                    Self {
                        env_value: Some(path.as_os_str().to_os_string()),
                        temp_file: Some(path),
                    }
                } else {
                    Self {
                        env_value: None,
                        temp_file: None,
                    }
                }
            }
            GoEnvSnapshot::Unbounded | GoEnvSnapshot::SpecialFile => Self {
                env_value: None,
                temp_file: None,
            },
        }
    }

    fn is_pinned(&self) -> bool {
        self.env_value.is_some()
    }

    fn apply(&self, cmd: &mut Command) {
        if let Some(val) = &self.env_value {
            cmd.env("GOENV", val);
        }
    }
}

impl Drop for TempGoEnvPin {
    fn drop(&mut self) {
        if let Some(path) = self.temp_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write_private_temp_goenv(bytes: &[u8]) -> Option<PathBuf> {
    write_private_temp_goenv_in(&std::env::temp_dir(), bytes)
}

fn write_private_temp_goenv_in(raw_tmp: &std::path::Path, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = resolve_temp_dir(raw_tmp).ok()?;
    if !tmp.is_absolute() {
        return None;
    }
    let pid = std::process::id();
    for _ in 0..16 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = tmp.join(format!("gnr8-goenv-{pid}-{nanos}-{n}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                if file.write_all(bytes).is_ok() {
                    return Some(path);
                }
                drop(file);
                let _ = std::fs::remove_file(&path);
                return None;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

/// Run the `goextract` helper against `target_dir` and return the parsed facts.
///
/// # Errors
///
/// - [`CoreError::GoToolchainMissing`] if the `go` binary cannot be spawned.
/// - [`CoreError::HelperExit`] if the helper exits non-zero (carries stderr).
/// - [`CoreError::FactsParse`] if stdout is not the expected JSON facts document.
/// - [`CoreError::GoToolchainSkew`] if the helper cannot type-check the language version the
///   analyzed module selects.
pub(crate) fn run_goextract(target_dir: &str) -> Result<facts::GoFacts, CoreError> {
    // Library entrypoints do not read ambient store env vars directly (see `store::Store::from_env`
    // contract); CLI/pipeline callers pass `Option<&Store>` explicitly into `goextract_identity`.
    let identity = goextract_identity(target_dir, None)?;
    Ok(run_goextract_with_identity(&identity, target_dir, &[], &[])?.facts)
}

fn build_goextract_invocation(
    binary: &std::path::Path,
    target_dir: &str,
    goroot: &str,
    gomodcache: &str,
    route_patterns: &[String],
    schema_patterns: &[String],
) -> Command {
    let mut cmd = Command::new(binary);
    cmd.arg(target_dir);
    cmd.arg("--compact");
    cmd.arg("--include-loaded-modules");
    if !goroot.is_empty() {
        cmd.args(["--goroot", goroot]);
    }
    if !gomodcache.is_empty() {
        cmd.args(["--gomodcache", gomodcache]);
    }
    for pattern in route_patterns {
        cmd.args(["--route-package", pattern]);
    }
    for pattern in schema_patterns {
        cmd.args(["--schema-package", pattern]);
    }
    cmd
}

fn append_goextract_toolchain_flags(cmd: &mut Command, tc: &GoToolchain) {
    // Always pass the host-resolved `GOWORK` and `GOFLAGS` explicitly (including empty values)
    // so `goextract` consumes one single source of truth without re-reading ambient env vars.
    cmd.args(["--gowork", &tc.gowork]);
    if !tc.target_os.is_empty() {
        cmd.args(["--goos", &tc.target_os]);
    }
    if !tc.target_arch.is_empty() {
        cmd.args(["--goarch", &tc.target_arch]);
    }
    if !tc.cgo_enabled.is_empty() {
        cmd.args(["--cgo-enabled", &tc.cgo_enabled]);
    }
    cmd.args(["--goflags", &tc.raw_goflags]);
}

/// Run the `goextract` helper against `target_dir`, with separate route and schema scopes.
///
/// Takes the already-resolved [`ExtractorIdentity`] so the caller that keyed a cache entry on it
/// runs the exact binary it keyed on, and pays for one `go env` rather than two.
///
/// # Errors
///
/// Same as [`run_goextract`].
pub(crate) fn run_goextract_with_identity(
    identity: &ExtractorIdentity,
    target_dir: &str,
    route_patterns: &[String],
    schema_patterns: &[String],
) -> Result<GoExtractOutput, CoreError> {
    let goenv_pin = TempGoEnvPin::from_snapshot(&identity.toolchain.goenv_snapshot);
    let mut cmd = build_goextract_invocation(
        &identity.binary,
        target_dir,
        &identity.toolchain.goroot,
        &identity.toolchain.gomodcache,
        route_patterns,
        schema_patterns,
    );
    append_goextract_toolchain_flags(&mut cmd, &identity.toolchain);
    apply_test_go_env_isolation(&mut cmd);
    goenv_pin.apply(&mut cmd);
    let mut parsed = match run_goextract_command(cmd) {
        Ok(parsed) => parsed,
        Err(CoreError::GoToolchainMissing { source })
            if source.kind() == std::io::ErrorKind::PermissionDenied
                && identity.store_dir.is_some() =>
        {
            // Store mounts (e.g. `noexec`) or security policies (e.g. Landlock/SELinux) can allow
            // writing/reading cached helpers while denying execution directly out of the Store.
            // Stage the exact verified Store bytes into the private local temp cache (re-verifying
            // length and BLAKE3 digest so `ExtractorIdentity` stays identical) and execute there.
            let staged = stage_verified_store_binary_to_local(identity).map_err(|stage_err| {
                CoreError::Io {
                    message: format!(
                        "executing cached goextract helper {} was denied ({source}) and staging a verified local copy failed: {stage_err}",
                        identity.binary.display()
                    ),
                }
            })?;
            let mut retry_cmd = build_goextract_invocation(
                &staged,
                target_dir,
                &identity.toolchain.goroot,
                &identity.toolchain.gomodcache,
                route_patterns,
                schema_patterns,
            );
            append_goextract_toolchain_flags(&mut retry_cmd, &identity.toolchain);
            apply_test_go_env_isolation(&mut retry_cmd);
            goenv_pin.apply(&mut retry_cmd);
            run_goextract_command(retry_cmd)?
        }
        Err(err) => return Err(err),
    };
    // Refuse the facts BEFORE any caller can cache, lower, or publish them. `go/types` admits
    // only the language version the helper was built with; a helper that is behind the module
    // reports every package gated on the newer release as a load error and still exits 0, so
    // without this the pipeline succeeds and writes a graph that describes nothing.
    if extractor_is_behind_module(
        &identity.toolchain.version,
        &parsed.facts.extractor_toolchain,
    ) {
        return Err(CoreError::GoToolchainSkew {
            module_toolchain: identity.toolchain.version.clone(),
            helper_toolchain: parsed.facts.extractor_toolchain,
            selection: identity.toolchain.selection.clone(),
            helper_path: identity.binary.display().to_string(),
        });
    }
    parsed.env_bracket_valid = goenv_pin.is_pinned()
        && identity.matches_pinned_env(target_dir, &goenv_pin)
        && snapshot_goenv_file(&identity.toolchain.goenv, target_dir)
            == identity.toolchain.goenv_snapshot;
    Ok(parsed)
}

/// Spawn one prepared `goextract` command from the sidecar directory and parse its stdout.
///
/// The single place a helper spawn failure, a non-zero exit, and malformed stdout each map to
/// their typed error — there is no second categorization path to drift from it.
fn run_goextract_command(mut cmd: Command) -> Result<GoExtractOutput, CoreError> {
    let dir = checked_sidecar_dir("goextract", goextract_dir()?)?;
    apply_resolved_tmpdir(&mut cmd);
    cmd.current_dir(dir);
    let output = run_command_with_fifo_guard(cmd)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr,
        });
    }

    let wire: GoExtractWire = serde_json::from_slice(&output.stdout)
        .map_err(|source| CoreError::FactsParse { source })?;
    Ok(wire.into())
}

/// The Go toolchain that will type-check the TARGET module.
///
/// Read from `target_dir`, not from the `goextract` directory, because that is where the decision is
/// made: `goextract/internal/load` hands `go/packages` a `Dir` of the analyzed module, so it is the
/// TARGET's own toolchain selection — which Go resolves upward from that module's `go` directive, not
/// merely whatever sits on `PATH` — that picks which files compile and which language version they
/// declare. `go/types` in turn admits only the language version the application was BUILT with, so
/// the binary has to be produced by at least that same toolchain.
///
/// [`ExtractorIdentity::module_toolchain`] carries this same reading into the extracted-facts cache
/// key (`sdk::builtins::go_gin_cache_key`), for the same reason.
/// Captured contents of the user's `GOENV` file when `go env -json` ran, so `goextract` can be
/// pinned to the exact same `GOENV` state and post-extraction bracketing can detect edits.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GoEnvSnapshot {
    Off,
    Bytes(Vec<u8>),
    Unbounded,
    SpecialFile,
}

const MAX_GOENV_SNAPSHOT_BYTES: u64 = 1024 * 1024;

fn effective_env_os(var: &str) -> Option<std::ffi::OsString> {
    if let Some(overridden) = test_go_env_override(var) {
        return Some(overridden);
    }
    if test_go_env_isolation_active() && var == "GOENV" {
        return Some(std::ffi::OsString::from("off"));
    }
    std::env::var_os(var)
}

fn resolve_relative_to(base: &str, raw: PathBuf) -> PathBuf {
    if raw.is_absolute() {
        raw
    } else {
        std::path::Path::new(base).join(raw)
    }
}

/// Run a Go toolchain, helper, or compiler subprocess and collect its output without allowing a
/// blocking or idle-writer named-pipe (`FIFO`) access anywhere in the subprocess tree (including
/// reparented pipe-holding descendants) to hang indefinitely.
fn run_command_with_fifo_guard(cmd: Command) -> Result<std::process::Output, CoreError> {
    #[cfg(target_os = "linux")]
    {
        run_command_with_linux_fifo_guard_inner(cmd, true)
    }
    #[cfg(target_os = "freebsd")]
    {
        run_command_with_freebsd_fifo_guard(cmd)
    }
    #[cfg(target_os = "macos")]
    {
        run_command_with_macos_fifo_guard(cmd)
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
    {
        let mut cmd = cmd;
        cmd.output()
            .map_err(|source| CoreError::GoToolchainMissing { source })
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
struct PipeDrain {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    handle: Option<std::thread::JoinHandle<()>>,
    buf: Option<Vec<u8>>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
impl PipeDrain {
    fn spawn<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("gnr8-pipe-drain".to_string())
            .spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut reader) = pipe {
                    let mut chunk = [0u8; 8192];
                    loop {
                        match reader.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                }
                let _ = tx.send(buf);
            })?;
        Ok(Self {
            rx,
            handle: Some(handle),
            buf: None,
        })
    }

    fn poll_done(&mut self, timeout: Option<Duration>) -> bool {
        if self.buf.is_some() {
            return true;
        }
        let received = match timeout {
            Some(wait) => self.rx.recv_timeout(wait).ok(),
            None => self.rx.try_recv().ok(),
        };
        if let Some(bytes) = received {
            self.buf = Some(bytes);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            return true;
        }
        false
    }

    fn take_bytes(&mut self) -> Vec<u8> {
        self.buf.take().unwrap_or_default()
    }

    fn finish_blocking(mut self) -> Vec<u8> {
        if let Some(bytes) = self.buf.take() {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            return bytes;
        }
        let bytes = self.rx.recv().unwrap_or_default();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        bytes
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn signal_unix_pid(pid: u32, signal: rustix::process::Signal) {
    if let Some(raw) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(raw, signal);
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn collect_descendants_from_ppid_map(
    roots: &[u32],
    ppid_map: &std::collections::BTreeMap<u32, u32>,
) -> Vec<u32> {
    let mut by_parent: std::collections::BTreeMap<u32, Vec<u32>> =
        std::collections::BTreeMap::new();
    for (&pid, &ppid) in ppid_map {
        by_parent.entry(ppid).or_default().push(pid);
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    for &root in roots {
        if seen.insert(root) {
            queue.push_back(root);
        }
    }
    while let Some(pid) = queue.pop_front() {
        order.push(pid);
        if let Some(children) = by_parent.get(&pid) {
            for &cpid in children {
                if seen.insert(cpid) {
                    queue.push_back(cpid);
                }
            }
        }
    }
    order
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
const fn fifo_guard_sleep_ms(has_observed: bool, poll_count: u32) -> u64 {
    if has_observed {
        15
    } else if poll_count < 4 {
        5
    } else if poll_count < 10 {
        15
    } else if poll_count < 20 {
        30
    } else {
        50
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn fifo_blocked_config_error() -> CoreError {
    CoreError::Config {
        message: "Go analysis blocked opening or reading a non-regular special file (FIFO)"
            .to_string(),
    }
}

#[cfg(target_os = "linux")]
fn parse_linux_stat_process_ids(bytes: &[u8]) -> Option<(u8, u32, u32, u32)> {
    // Parse raw bytes after the LAST `)` so arbitrary non-UTF-8 bytes, spaces, or parentheses in
    // `comm` never break state/PPID/PGRP/session extraction.
    let rparen = bytes.iter().rposition(|&b| b == b')')?;
    let after = bytes.get(rparen + 1..)?;
    let mut fields = after
        .split(u8::is_ascii_whitespace)
        .filter(|tok| !tok.is_empty());
    let state = *fields.next()?.first()?;
    let ppid = std::str::from_utf8(fields.next()?)
        .ok()?
        .parse::<u32>()
        .ok()?;
    let pgrp = std::str::from_utf8(fields.next()?)
        .ok()?
        .parse::<u32>()
        .ok()?;
    let session = std::str::from_utf8(fields.next()?)
        .ok()?
        .parse::<u32>()
        .ok()?;
    Some((state, ppid, pgrp, session))
}

#[cfg(target_os = "linux")]
fn parse_linux_stat_state_and_ppid(bytes: &[u8]) -> Option<(u8, u32)> {
    parse_linux_stat_process_ids(bytes).map(|(state, ppid, _, _)| (state, ppid))
}

#[cfg(target_os = "linux")]
fn linux_proc_process_ids(pid: u32) -> Option<(u8, u32, u32, u32)> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_linux_stat_process_ids(&bytes)
}

#[cfg(target_os = "linux")]
fn linux_proc_state_and_ppid(pid: u32) -> Option<(u8, u32)> {
    linux_proc_process_ids(pid).map(|(state, ppid, _, _)| (state, ppid))
}

#[cfg(target_os = "linux")]
fn linux_direct_child_pids(self_pid: u32, owner_uid: u32) -> Vec<u32> {
    let mut out = std::collections::BTreeSet::new();
    let mut missing_children_file = false;
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{self_pid}/task")) {
        for entry in tasks.flatten() {
            let children_path = entry.path().join("children");
            match std::fs::read_to_string(&children_path) {
                Ok(children) => {
                    for tok in children.split_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>() {
                            out.insert(cpid);
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    if entry.path().exists() {
                        missing_children_file = true;
                    }
                }
                Err(_) => {}
            }
        }
    } else {
        missing_children_file = true;
    }
    if missing_children_file {
        for (pid, ppid) in build_linux_uid_ppid_map(owner_uid) {
            if ppid == self_pid {
                out.insert(pid);
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(target_os = "linux")]
enum LinuxPriorSubreaper {
    Unchanged,
    Restore(Option<rustix::process::Pid>),
}

#[cfg(target_os = "linux")]
struct LinuxSubreaperState {
    active: usize,
    prior: LinuxPriorSubreaper,
    pre_detached_children: std::collections::BTreeSet<u32>,
}

#[cfg(target_os = "linux")]
struct LinuxSubreaperGuard;

#[cfg(target_os = "linux")]
impl LinuxSubreaperGuard {
    fn state() -> &'static std::sync::Mutex<LinuxSubreaperState> {
        static STATE: std::sync::OnceLock<std::sync::Mutex<LinuxSubreaperState>> =
            std::sync::OnceLock::new();
        STATE.get_or_init(|| {
            std::sync::Mutex::new(LinuxSubreaperState {
                active: 0,
                prior: LinuxPriorSubreaper::Unchanged,
                pre_detached_children: std::collections::BTreeSet::new(),
            })
        })
    }

    fn snapshot_pre_detached() -> std::collections::BTreeSet<u32> {
        Self::state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pre_detached_children
            .clone()
    }

    /// Enable Linux `PR_SET_CHILD_SUBREAPER` while guarded Go commands are running so orphaned
    /// grandchildren are reparented to this process rather than PID 1. Keeping reparented orphans
    /// in our own descendant tree preserves direct `/proc/<pid>/task/<tid>/syscall` inspection
    /// under Yama `ptrace_scope=1` (eliminating heuristics) and confines pipe-holder scans to our
    /// own process subtree.
    fn acquire() -> Self {
        let mut state = Self::state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active == 0 {
            let self_pid = std::process::id();
            let owner_uid = store::current_euid();
            let tracked = LinuxBackgroundReaper::tracked_ids();
            let mut pre_detached = std::collections::BTreeSet::new();
            if let Some((_, _, _, self_sid)) = linux_proc_process_ids(self_pid) {
                for cpid in linux_direct_child_pids(self_pid, owner_uid) {
                    if let Some((_, ppid, pgrp, sid)) = linux_proc_process_ids(cpid) {
                        if ppid == self_pid
                            && sid != self_sid
                            && !tracked.contains(&cpid)
                            && !tracked.contains(&pgrp)
                        {
                            pre_detached.insert(cpid);
                        }
                    }
                }
            }
            state.pre_detached_children = pre_detached;
            let prior = rustix::process::child_subreaper().ok();
            if rustix::process::set_child_subreaper(Some(rustix::process::getpid())).is_ok() {
                if let Some(prev) = prior {
                    state.prior = LinuxPriorSubreaper::Restore(prev);
                }
            }
        }
        state.active = state.active.saturating_add(1);
        Self
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxSubreaperGuard {
    fn drop(&mut self) {
        let mut state = Self::state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        if state.active == 0 {
            let prior = std::mem::replace(&mut state.prior, LinuxPriorSubreaper::Unchanged);
            if let LinuxPriorSubreaper::Restore(prev) = prior {
                let _ = rustix::process::set_child_subreaper(prev);
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct LinuxActiveRootPidGuard {
    pid: Option<u32>,
}

#[cfg(target_os = "linux")]
impl LinuxActiveRootPidGuard {
    fn set() -> &'static std::sync::Mutex<std::collections::BTreeSet<u32>> {
        static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<u32>>> =
            std::sync::OnceLock::new();
        ACTIVE.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()))
    }

    fn register(pid: u32) -> Self {
        Self::set()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid);
        Self { pid: Some(pid) }
    }

    fn release(&mut self) {
        if let Some(pid) = self.pid.take() {
            Self::set()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&pid);
        }
    }

    fn snapshot_others(exclude_pid: Option<u32>) -> std::collections::BTreeSet<u32> {
        let active = Self::set()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active
            .iter()
            .copied()
            .filter(|&pid| Some(pid) != exclude_pid)
            .collect()
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxActiveRootPidGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(target_os = "linux")]
fn linux_spawn_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Reap all exited children in `pgid` in a single loop without a second `waitpgid` race.
/// Returns `true` when at least one child in `pgid` is still alive (`Ok(None)`), or `false`
/// when `pgid` has no remaining children (`Err(ECHILD)`).
#[cfg(target_os = "linux")]
fn reap_linux_pgid_once(pgid: rustix::process::Pid) -> bool {
    loop {
        match rustix::process::waitpgid(pgid, rustix::process::WaitOptions::NOHANG) {
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// Discover direct children of `self_pid` that created a detached session (`sid != self_sid`, e.g.
/// via `setsid`) and were adopted by `PR_SET_CHILD_SUBREAPER`, excluding any pre-existing detached
/// children, any active guarded root `Child`, and any IDs in `already_tracked`.
#[cfg(target_os = "linux")]
fn collect_linux_adopted_detached_targets(
    self_pid: u32,
    owner_uid: u32,
    already_tracked: &std::collections::BTreeSet<u32>,
) -> Vec<LinuxReapTarget> {
    let Some((_, _, self_pgrp, self_session)) = linux_proc_process_ids(self_pid) else {
        return Vec::new();
    };
    let pre_detached = LinuxSubreaperGuard::snapshot_pre_detached();
    let active_roots = LinuxActiveRootPidGuard::snapshot_others(None);
    let mut out = Vec::new();
    for cpid in linux_direct_child_pids(self_pid, owner_uid) {
        if pre_detached.contains(&cpid)
            || active_roots.contains(&cpid)
            || already_tracked.contains(&cpid)
        {
            continue;
        }
        let Some((_, ppid, pgrp, sid)) = linux_proc_process_ids(cpid) else {
            continue;
        };
        if ppid != self_pid || sid == self_session || already_tracked.contains(&pgrp) {
            continue;
        }
        let target = if pgrp == self_pgrp {
            i32::try_from(cpid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .map(LinuxReapTarget::Pid)
        } else {
            i32::try_from(pgrp)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .map(LinuxReapTarget::Pgid)
        };
        if let Some(target) = target {
            if !out.contains(&target) {
                out.push(target);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinuxReapTarget {
    Pgid(rustix::process::Pid),
    Pid(rustix::process::Pid),
}

#[cfg(target_os = "linux")]
struct LinuxBackgroundReaper {
    pending: std::sync::Mutex<Vec<LinuxReapTarget>>,
    notify: std::sync::Condvar,
}

#[cfg(target_os = "linux")]
impl LinuxBackgroundReaper {
    fn global() -> &'static Self {
        static REAPER: std::sync::OnceLock<LinuxBackgroundReaper> = std::sync::OnceLock::new();
        REAPER.get_or_init(|| Self {
            pending: std::sync::Mutex::new(Vec::new()),
            notify: std::sync::Condvar::new(),
        })
    }

    fn tracked_ids() -> std::collections::BTreeSet<u32> {
        let reaper = Self::global();
        let queue = reaper
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue
            .iter()
            .filter_map(|&target| match target {
                LinuxReapTarget::Pgid(id) | LinuxReapTarget::Pid(id) => {
                    u32::try_from(id.as_raw_nonzero().get()).ok()
                }
            })
            .collect()
    }

    fn ensure_started() {
        static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        STARTED.get_or_init(|| {
            let _ = std::thread::Builder::new()
                .name("gnr8-subreaper".to_string())
                .spawn(|| {
                    let reaper = Self::global();
                    let self_pid = std::process::id();
                    let owner_uid = store::current_euid();
                    loop {
                        let mut queue = reaper
                            .pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while queue.is_empty() {
                            queue = reaper
                                .notify
                                .wait(queue)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        let mut pgid_finished = false;
                        queue.retain(|&target| match target {
                            LinuxReapTarget::Pgid(pgid) => {
                                let still_alive = reap_linux_pgid_once(pgid);
                                if !still_alive {
                                    pgid_finished = true;
                                }
                                still_alive
                            }
                            LinuxReapTarget::Pid(pid) => matches!(
                                rustix::process::waitpid(
                                    Some(pid),
                                    rustix::process::WaitOptions::NOHANG,
                                ),
                                Ok(None)
                            ),
                        });
                        let mut has_more = !queue.is_empty();
                        drop(queue);
                        if pgid_finished {
                            // Scan outside the `pending` lock so `LinuxSubreaperGuard::state()` is
                            // never acquired while `pending` is held (strict acyclic lock order).
                            let empty_tracked = std::collections::BTreeSet::new();
                            let discovered = collect_linux_adopted_detached_targets(
                                self_pid,
                                owner_uid,
                                &empty_tracked,
                            );
                            if !discovered.is_empty() {
                                let mut queue = reaper
                                    .pending
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                for target in discovered {
                                    if !queue.contains(&target) {
                                        queue.push(target);
                                    }
                                }
                                has_more = !queue.is_empty();
                            }
                        }
                        if has_more {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    }
                });
        });
    }

    fn enqueue(targets: Vec<LinuxReapTarget>) {
        if targets.is_empty() {
            return;
        }
        Self::ensure_started();
        let reaper = Self::global();
        let mut queue = reaper
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for target in targets {
            if !queue.contains(&target) {
                queue.push(target);
            }
        }
        reaper.notify.notify_one();
    }
}

#[cfg(target_os = "linux")]
fn push_unique_reap_target(
    pending_groups: &mut Vec<rustix::process::Pid>,
    pending_pids: &mut Vec<rustix::process::Pid>,
    target: LinuxReapTarget,
) {
    match target {
        LinuxReapTarget::Pgid(pgid) => {
            if !pending_groups.contains(&pgid) {
                pending_groups.push(pgid);
            }
        }
        LinuxReapTarget::Pid(pid) => {
            if !pending_pids.contains(&pid) {
                pending_pids.push(pid);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn reap_linux_command_group(
    child_pgid: Option<rustix::process::Pid>,
    owned_nonroot_pids: &std::collections::BTreeSet<u32>,
    self_pid: u32,
    owner_uid: u32,
    after_kill: bool,
) {
    let child_pgid_u32 = child_pgid.and_then(|p| u32::try_from(p.as_raw_nonzero().get()).ok());
    let mut pending_groups: Vec<rustix::process::Pid> = child_pgid.into_iter().collect();
    let mut pending_pids: Vec<rustix::process::Pid> = owned_nonroot_pids
        .iter()
        .filter(|&&pid| {
            // Skip PIDs already in `child_pgid` so `waitpid` never double-waits a PID after
            // `waitpgid(child_pgid)` reaps it.
            linux_proc_process_ids(pid).is_some_and(|(_, _, pgrp, _)| Some(pgrp) != child_pgid_u32)
        })
        .filter_map(|&pid| {
            i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        })
        .collect();
    let already_tracked = LinuxBackgroundReaper::tracked_ids();
    let max_attempts = if after_kill { 25 } else { 5 };
    for attempt in 0..max_attempts {
        for target in collect_linux_adopted_detached_targets(self_pid, owner_uid, &already_tracked)
        {
            push_unique_reap_target(&mut pending_groups, &mut pending_pids, target);
        }
        let prev_groups = pending_groups.len();
        pending_groups.retain(|&pgid| reap_linux_pgid_once(pgid));
        pending_pids.retain(|&raw_pid| {
            matches!(
                rustix::process::waitpid(Some(raw_pid), rustix::process::WaitOptions::NOHANG),
                Ok(None)
            )
        });
        // If a process group reached `ECHILD` because a child detached via `setsid()` between the
        // pre-wait scan and `waitpgid`, rescan immediately so the detached session is never missed.
        if pending_groups.len() < prev_groups {
            for target in
                collect_linux_adopted_detached_targets(self_pid, owner_uid, &already_tracked)
            {
                push_unique_reap_target(&mut pending_groups, &mut pending_pids, target);
            }
            pending_groups.retain(|&pgid| reap_linux_pgid_once(pgid));
            pending_pids.retain(|&raw_pid| {
                matches!(
                    rustix::process::waitpid(Some(raw_pid), rustix::process::WaitOptions::NOHANG),
                    Ok(None)
                )
            });
        }
        if pending_groups.is_empty() && pending_pids.is_empty() {
            return;
        }
        if attempt + 1 < max_attempts {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    // Any adopted descendant still alive after the brief synchronous check (e.g. a redirected
    // or `setsid`-detached background child that intentionally outlived the command) is handed
    // to the lazy background reaper so `self_pid` never leaks zombies after the command returns.
    let mut deferred = Vec::with_capacity(pending_groups.len() + pending_pids.len());
    for pgid in pending_groups {
        deferred.push(LinuxReapTarget::Pgid(pgid));
    }
    for pid in pending_pids {
        deferred.push(LinuxReapTarget::Pid(pid));
    }
    LinuxBackgroundReaper::enqueue(deferred);
}

#[cfg(target_os = "linux")]
fn linux_task_state(pid: u32, tid: u32) -> Option<u8> {
    let bytes = std::fs::read(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    parse_linux_stat_state_and_ppid(&bytes).map(|(state, _)| state)
}

#[cfg(target_os = "linux")]
fn parse_linux_hex_u64(tok: &str) -> Option<u64> {
    let hex = tok
        .strip_prefix("0x")
        .or_else(|| tok.strip_prefix("0X"))
        .unwrap_or(tok);
    u64::from_str_radix(hex, 16).ok()
}

#[cfg(target_os = "linux")]
fn parse_linux_open_syscall_signature(text: &str) -> Option<(u64, u64, u64, u64, u64)> {
    let mut fields = text.split_whitespace();
    let nr = fields.next()?.parse::<u64>().ok()?;
    let arg0 = parse_linux_hex_u64(fields.next()?)?;
    let arg1 = parse_linux_hex_u64(fields.next()?)?;
    let arg2 = parse_linux_hex_u64(fields.next()?)?;
    let _arg3 = fields.next()?;
    let _arg4 = fields.next()?;
    let _arg5 = fields.next()?;
    let sp = parse_linux_hex_u64(fields.next()?)?;
    let pc = parse_linux_hex_u64(fields.next()?)?;
    let nonblock = u64::from(rustix::fs::OFlags::NONBLOCK.bits());
    let is_blocking_open = match () {
        () if cfg!(target_arch = "x86_64") => {
            (nr == 2 && (arg1 & nonblock) == 0)
                || (nr == 257 && (arg2 & nonblock) == 0)
                || nr == 437
        }
        () if cfg!(any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )) =>
        {
            (nr == 56 && (arg2 & nonblock) == 0) || nr == 437
        }
        () if cfg!(target_arch = "x86") => {
            (nr == 5 && (arg1 & nonblock) == 0)
                || (nr == 295 && (arg2 & nonblock) == 0)
                || nr == 437
        }
        () if cfg!(target_arch = "arm") => {
            (nr == 5 && (arg1 & nonblock) == 0)
                || (nr == 322 && (arg2 & nonblock) == 0)
                || nr == 437
        }
        () if cfg!(any(target_arch = "powerpc", target_arch = "powerpc64")) => {
            (nr == 5 && (arg1 & nonblock) == 0)
                || (nr == 286 && (arg2 & nonblock) == 0)
                || nr == 437
        }
        () if cfg!(target_arch = "s390x") => {
            (nr == 5 && (arg1 & nonblock) == 0)
                || (nr == 288 && (arg2 & nonblock) == 0)
                || nr == 437
        }
        () => nr == 437,
    };
    is_blocking_open.then_some((nr, arg0, arg1, sp, pc))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LinuxFifoIndicator {
    Wchan {
        pid: u32,
        tid: u32,
    },
    OpenSyscall {
        pid: u32,
        tid: u32,
        nr: u64,
        arg0: u64,
        arg1: u64,
        sp: u64,
        pc: u64,
    },
    OpenNamedFifo {
        pid: u32,
        fd: u32,
        dev: u64,
        ino: u64,
    },
}

#[cfg(target_os = "linux")]
impl LinuxFifoIndicator {
    const fn required_consecutive_polls(self) -> u8 {
        match self {
            Self::Wchan { .. } | Self::OpenNamedFifo { .. } => 2,
            Self::OpenSyscall { .. } => 3,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxFdInfo {
    flags: u32,
    mnt_id: Option<u64>,
    ino: Option<u64>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinuxPipeIdentity {
    link_target: std::ffi::OsString,
    mnt_id: u64,
    ino: u64,
}

#[cfg(target_os = "linux")]
fn parse_linux_fdinfo(text: &str) -> Option<LinuxFdInfo> {
    let mut flags: Option<u32> = None;
    let mut mnt_id: Option<u64> = None;
    let mut ino: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("flags:") {
            flags = u32::from_str_radix(rest.trim(), 8).ok();
        } else if let Some(rest) = line.strip_prefix("mnt_id:") {
            mnt_id = rest.trim().parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("ino:") {
            ino = rest.trim().parse::<u64>().ok();
        }
    }
    Some(LinuxFdInfo {
        flags: flags?,
        mnt_id,
        ino,
    })
}

#[cfg(target_os = "linux")]
fn linux_fdinfo(path: &str) -> Option<LinuxFdInfo> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_linux_fdinfo(&text)
}

#[cfg(target_os = "linux")]
fn linux_fdinfo_flags(path: &str) -> Option<u32> {
    linux_fdinfo(path).map(|info| info.flags)
}

#[cfg(target_os = "linux")]
fn collect_linux_self_inherited_fifos() -> std::collections::BTreeSet<(u32, u64, u64, u32)> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let cloexec = rustix::fs::OFlags::CLOEXEC.bits();
    let accmode = rustix::fs::OFlags::ACCMODE.bits();
    let mut inherited = std::collections::BTreeSet::new();
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return inherited;
    };
    for entry in entries.flatten() {
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if fd < 3 {
            continue;
        }
        // Only record fds that lack O_CLOEXEC (and can therefore actually be inherited by the
        // spawned child); fds opened with O_CLOEXEC in this process are closed on exec and must
        // not mask a child opening the same FIFO onto the same fd number.
        let Some(flags) = linux_fdinfo_flags(&format!("/proc/self/fdinfo/{fd}")) else {
            continue;
        };
        if (flags & cloexec) != 0 {
            continue;
        }
        let path = entry.path();
        let Ok(target) = std::fs::read_link(&path) else {
            continue;
        };
        if !target.as_os_str().as_bytes().starts_with(b"/") {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.file_type().is_fifo() {
                inherited.insert((fd, meta.dev(), meta.ino(), flags & accmode));
            }
        }
    }
    inherited
}

#[cfg(target_os = "linux")]
fn linux_proc_holds_pipe_write_end(pid: u32, pipes: &[LinuxPipeIdentity]) -> bool {
    if pipes.is_empty() {
        return false;
    }
    let accmode = rustix::fs::OFlags::ACCMODE.bits();
    let rdonly = rustix::fs::OFlags::RDONLY.bits();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        if !pipes
            .iter()
            .any(|pipe| target.as_os_str() == pipe.link_target.as_os_str())
        {
            continue;
        }
        let Some(fd_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Read `/proc/<pid>/fdinfo/<fd>` once: Linux's `seq_show` pins a single `struct file *`
        // while formatting `flags:`, `mnt_id:`, and `ino:`, eliminating any TOCTOU window where a
        // sibling closes our `O_RDONLY` read end and reuses that fd number for an unrelated write.
        // Check ALL fd numbers (including duplicated `O_CLOEXEC` descriptors above fd 2) so a
        // reparented writer holding a duplicated write end never escapes detection.
        if let Some(info) = linux_fdinfo(&format!("/proc/{pid}/fdinfo/{fd_name}")) {
            if (info.flags & accmode) != rdonly
                && pipes
                    .iter()
                    .any(|pipe| info.mnt_id == Some(pipe.mnt_id) && info.ino == Some(pipe.ino))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn collect_linux_pipe_holder_pids(
    pipes: &[LinuxPipeIdentity],
    self_pid: u32,
    owner_uid: u32,
    my_root_pid: Option<u32>,
    skip_pids: &std::collections::BTreeSet<u32>,
) -> Vec<u32> {
    if pipes.is_empty() {
        return Vec::new();
    }
    // Because `LinuxSubreaperGuard` sets `PR_SET_CHILD_SUBREAPER` before spawning `cmd`, every
    // living or reparented descendant of the command remains inside `self_pid`'s own process
    // subtree. Prune `skip_pids` and other concurrent guarded commands' root PIDs so parallel
    // threads never inspect or interfere with each other's subprocess trees.
    let mut prune = LinuxActiveRootPidGuard::snapshot_others(my_root_pid);
    prune.extend(skip_pids.iter().copied());
    let mut holders = Vec::new();
    for pid in collect_linux_descendants_from_roots(&[self_pid], owner_uid, &prune) {
        if pid == self_pid || prune.contains(&pid) {
            continue;
        }
        if linux_proc_holds_pipe_write_end(pid, pipes) {
            holders.push(pid);
        }
    }
    holders
}

#[cfg(target_os = "linux")]
fn build_linux_uid_ppid_map(owner_uid: u32) -> std::collections::BTreeMap<u32, u32> {
    use std::os::unix::fs::MetadataExt as _;

    let mut ppid_map = std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return ppid_map;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if entry.metadata().is_ok_and(|meta| meta.uid() == owner_uid) {
            if let Some((_, ppid)) = linux_proc_state_and_ppid(pid) {
                ppid_map.insert(pid, ppid);
            }
        }
    }
    ppid_map
}

#[cfg(target_os = "linux")]
fn collect_linux_descendants_from_roots(
    roots: &[u32],
    owner_uid: u32,
    prune_pids: &std::collections::BTreeSet<u32>,
) -> Vec<u32> {
    let mut seen = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    let mut missing_children_file = false;
    for &root in roots {
        if !prune_pids.contains(&root) && seen.insert(root) {
            queue.push_back(root);
        }
    }
    while let Some(pid) = queue.pop_front() {
        order.push(pid);
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in tasks.flatten() {
            let children_path = entry.path().join("children");
            match std::fs::read_to_string(&children_path) {
                Ok(children) => {
                    for tok in children.split_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>() {
                            if !prune_pids.contains(&cpid) && seen.insert(cpid) {
                                queue.push_back(cpid);
                            }
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    if entry.path().exists() {
                        missing_children_file = true;
                    }
                }
                Err(_) => {}
            }
        }
    }
    if missing_children_file {
        let ppid_map = build_linux_uid_ppid_map(owner_uid);
        return collect_descendants_from_ppid_map(roots, &ppid_map)
            .into_iter()
            .filter(|pid| !prune_pids.contains(pid))
            .collect();
    }
    order
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn find_linux_fifo_indicators(
    pids: &[u32],
    self_inherited_fifos: &std::collections::BTreeSet<(u32, u64, u64, u32)>,
    allow_wchan: bool,
) -> std::collections::BTreeSet<LinuxFifoIndicator> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let accmode = rustix::fs::OFlags::ACCMODE.bits();
    let mut indicators = std::collections::BTreeSet::new();
    for &pid in pids {
        // 1. Detect already-opened named FIFOs (e.g. idle writer `exec 3<>blocked.go`, where
        //    `open()` completes immediately and Go waits in `ep_poll` for data).
        if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            for entry in fds.flatten() {
                let Some(fd) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                else {
                    continue;
                };
                let fd_path = entry.path();
                let Ok(target) = std::fs::read_link(&fd_path) else {
                    continue;
                };
                // Anonymous pipes resolve to `pipe:[inode]`; named FIFOs resolve to a mounted
                // filesystem path starting with `/`. Checking raw bytes handles non-UTF-8 names.
                if !target.as_os_str().as_bytes().starts_with(b"/") {
                    continue;
                }
                if let Ok(meta) = std::fs::metadata(&fd_path) {
                    if meta.file_type().is_fifo() {
                        let is_inherited = !self_inherited_fifos.is_empty()
                            && linux_fdinfo_flags(&format!("/proc/{pid}/fdinfo/{fd}")).is_some_and(
                                |flags| {
                                    self_inherited_fifos.contains(&(
                                        fd,
                                        meta.dev(),
                                        meta.ino(),
                                        flags & accmode,
                                    ))
                                },
                            );
                        if !is_inherited {
                            indicators.insert(LinuxFifoIndicator::OpenNamedFifo {
                                pid,
                                fd,
                                dev: meta.dev(),
                                ino: meta.ino(),
                            });
                        }
                    }
                }
            }
        }

        // 2. Detect threads blocked inside `fifo_open` (`wait_for_partner` / `fifo_open`), or when
        //    `wchan` is unreadable/`"0"`, interruptible sleep (`S`) stuck in `open`/`openat`/`openat2`.
        //    Because `LinuxSubreaperGuard` keeps all reparented descendants inside our own process
        //    tree, `/proc/<pid>/task/<tid>/syscall` stays readable even under Yama `ptrace_scope=1`.
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in tasks.flatten() {
            let Some(tid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let wchan_str = if allow_wchan {
                std::fs::read_to_string(entry.path().join("wchan")).ok()
            } else {
                None
            };
            let wchan_trimmed = wchan_str.as_deref().map_or("", str::trim);
            if matches!(wchan_trimmed, "wait_for_partner" | "fifo_open") {
                indicators.insert(LinuxFifoIndicator::Wchan { pid, tid });
                continue;
            }
            if wchan_trimmed.is_empty() || wchan_trimmed == "0" {
                if linux_task_state(pid, tid) != Some(b'S') {
                    continue;
                }
                if let Ok(syscall_text) = std::fs::read_to_string(entry.path().join("syscall")) {
                    if let Some((nr, arg0, arg1, sp, pc)) =
                        parse_linux_open_syscall_signature(&syscall_text)
                    {
                        indicators.insert(LinuxFifoIndicator::OpenSyscall {
                            pid,
                            tid,
                            nr,
                            arg0,
                            arg1,
                            sp,
                            pc,
                        });
                    }
                }
            }
        }
    }
    indicators
}

#[cfg(target_os = "linux")]
fn linux_pid_is_owned(
    pid: u32,
    root_pid: Option<u32>,
    pipes: &[LinuxPipeIdentity],
    owned_set: &std::collections::BTreeSet<u32>,
    self_pid: u32,
) -> bool {
    if pid == self_pid {
        return false;
    }
    if root_pid == Some(pid) || linux_proc_holds_pipe_write_end(pid, pipes) {
        return true;
    }
    linux_proc_state_and_ppid(pid).is_some_and(|(_, ppid)| owned_set.contains(&ppid))
}

#[cfg(target_os = "linux")]
fn terminate_linux_process_trees(
    child: &mut std::process::Child,
    child_reaped: bool,
    pipes: &[LinuxPipeIdentity],
    self_pid: u32,
    owner_uid: u32,
    owned_nonroot_pids: &mut std::collections::BTreeSet<u32>,
) {
    let root_pid = (!child_reaped).then_some(child.id());
    let empty_skip = std::collections::BTreeSet::new();
    let collect_owned = || {
        let mut roots = Vec::new();
        if let Some(rp) = root_pid {
            roots.push(rp);
        }
        roots.extend(collect_linux_pipe_holder_pids(
            pipes,
            self_pid,
            owner_uid,
            root_pid,
            &empty_skip,
        ));
        collect_linux_descendants_from_roots(&roots, owner_uid, &empty_skip)
    };

    // Freeze all owned trees (direct descendants + verified pipe write-end holders) top-down
    // before sending SIGKILL bottom-up, and always send SIGCONT to any stopped PID that was not
    // killed so teardown can never strand a stopped process.
    let mut visited_stop = std::collections::BTreeSet::new();
    let mut actually_stopped = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let owned = collect_owned();
        let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
        let mut added = false;
        for &pid in &owned {
            if visited_stop.insert(pid) {
                added = true;
                if linux_pid_is_owned(pid, root_pid, pipes, &owned_set, self_pid) {
                    signal_unix_pid(pid, rustix::process::Signal::STOP);
                    actually_stopped.insert(pid);
                }
            }
        }
        if !added {
            break;
        }
    }
    let owned = collect_owned();
    let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
    let mut killed = std::collections::BTreeSet::new();
    for &pid in owned.iter().rev() {
        if root_pid == Some(pid) {
            continue;
        }
        if linux_pid_is_owned(pid, root_pid, pipes, &owned_set, self_pid) {
            signal_unix_pid(pid, rustix::process::Signal::KILL);
            killed.insert(pid);
            owned_nonroot_pids.insert(pid);
        }
    }
    if let Some(rp) = root_pid {
        let _ = child.kill();
        let _ = child.wait();
        killed.insert(rp);
    }
    for pid in actually_stopped {
        if !killed.contains(&pid) {
            signal_unix_pid(pid, rustix::process::Signal::CONT);
        }
    }
}

#[cfg(target_os = "linux")]
fn finish_linux_drains_after_kill(
    stdout_drain: &mut PipeDrain,
    stderr_drain: &mut PipeDrain,
    pipes: &[LinuxPipeIdentity],
    self_pid: u32,
    owner_uid: u32,
    owned_nonroot_pids: &mut std::collections::BTreeSet<u32>,
) {
    let empty_skip = std::collections::BTreeSet::new();
    for _ in 0..50 {
        let out_done = stdout_drain.poll_done(Some(Duration::from_millis(5)));
        let err_done = stderr_drain.poll_done(Some(Duration::from_millis(5)));
        if out_done && err_done {
            return;
        }
        let stragglers =
            collect_linux_pipe_holder_pids(pipes, self_pid, owner_uid, None, &empty_skip);
        if stragglers.is_empty() {
            continue;
        }
        let all = collect_linux_descendants_from_roots(&stragglers, owner_uid, &empty_skip);
        let all_set: std::collections::BTreeSet<u32> = all.iter().copied().collect();
        let mut actually_stopped = std::collections::BTreeSet::new();
        for &pid in &all {
            if linux_pid_is_owned(pid, None, pipes, &all_set, self_pid) {
                signal_unix_pid(pid, rustix::process::Signal::STOP);
                actually_stopped.insert(pid);
            }
        }
        let mut killed = std::collections::BTreeSet::new();
        for &pid in all.iter().rev() {
            if linux_pid_is_owned(pid, None, pipes, &all_set, self_pid) {
                signal_unix_pid(pid, rustix::process::Signal::KILL);
                killed.insert(pid);
                owned_nonroot_pids.insert(pid);
            }
        }
        for pid in actually_stopped {
            if !killed.contains(&pid) {
                signal_unix_pid(pid, rustix::process::Signal::CONT);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn run_command_with_linux_fifo_guard_inner(
    mut cmd: Command,
    allow_wchan: bool,
) -> Result<std::process::Output, CoreError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt as _;

    let _subreaper = LinuxSubreaperGuard::acquire();
    let self_pid = std::process::id();
    let owner_uid = store::current_euid();
    let self_inherited_fifos = collect_linux_self_inherited_fifos();

    // Place the spawned command into its own unique process group (`pgid = child.id()`) so every
    // adopted descendant (including short-lived or stdout-redirected background processes) can be
    // reaped cleanly via `waitpgid(child_pgid, NOHANG)` without touching any other thread's Child.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    // Serialize `spawn()` + root PID registration across guarded threads so concurrent threads
    // cannot inherit each other's temporary `pipe2(O_CLOEXEC)` write ends during `fork..execve`
    // and every active guarded root PID is registered before any sibling scans `/proc`.
    let (mut child, root_child_pid, mut active_root_guard) = {
        let _spawn_guard = linux_spawn_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let child = cmd
            .spawn()
            .map_err(|source| CoreError::GoToolchainMissing { source })?;
        let root_child_pid = child.id();
        let active_root_guard = LinuxActiveRootPidGuard::register(root_child_pid);
        (child, root_child_pid, active_root_guard)
    };
    let child_pgid = i32::try_from(root_child_pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let mut owned_nonroot_pids: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    let mut pipe_ids = Vec::with_capacity(2);
    for raw_fd in [
        child.stdout.as_ref().map(AsRawFd::as_raw_fd),
        child.stderr.as_ref().map(AsRawFd::as_raw_fd),
    ]
    .into_iter()
    .flatten()
    {
        if let (Ok(target), Some(info)) = (
            std::fs::read_link(format!("/proc/self/fd/{raw_fd}")),
            linux_fdinfo(&format!("/proc/self/fdinfo/{raw_fd}")),
        ) {
            if let (Some(mnt_id), Some(ino)) = (info.mnt_id, info.ino) {
                pipe_ids.push(LinuxPipeIdentity {
                    link_target: target.into_os_string(),
                    mnt_id,
                    ino,
                });
            }
        }
    }

    let mut stdout_drain = match PipeDrain::spawn(child.stdout.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_linux_process_trees(
                &mut child,
                false,
                &pipe_ids,
                self_pid,
                owner_uid,
                &mut owned_nonroot_pids,
            );
            active_root_guard.release();
            reap_linux_command_group(child_pgid, &owned_nonroot_pids, self_pid, owner_uid, true);
            return Err(CoreError::Io {
                message: format!("failed to spawn stdout drain thread for Go subprocess: {source}"),
            });
        }
    };
    let mut stderr_drain = match PipeDrain::spawn(child.stderr.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_linux_process_trees(
                &mut child,
                false,
                &pipe_ids,
                self_pid,
                owner_uid,
                &mut owned_nonroot_pids,
            );
            active_root_guard.release();
            let _ = stdout_drain.finish_blocking();
            reap_linux_command_group(child_pgid, &owned_nonroot_pids, self_pid, owner_uid, true);
            return Err(CoreError::Io {
                message: format!("failed to spawn stderr drain thread for Go subprocess: {source}"),
            });
        }
    };

    let empty_prune = std::collections::BTreeSet::new();
    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut streaks: std::collections::BTreeMap<LinuxFifoIndicator, u8> =
        std::collections::BTreeMap::new();
    let mut cached_pipe_holders: Vec<u32> = Vec::new();
    let mut last_pipe_scan = std::time::Instant::now();
    let mut poll_count: u32 = 0;

    loop {
        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    active_root_guard.release();
                    exit_status = Some(status);
                }
                Err(source) => {
                    terminate_linux_process_trees(
                        &mut child,
                        false,
                        &pipe_ids,
                        self_pid,
                        owner_uid,
                        &mut owned_nonroot_pids,
                    );
                    active_root_guard.release();
                    finish_linux_drains_after_kill(
                        &mut stdout_drain,
                        &mut stderr_drain,
                        &pipe_ids,
                        self_pid,
                        owner_uid,
                        &mut owned_nonroot_pids,
                    );
                    reap_linux_command_group(
                        child_pgid,
                        &owned_nonroot_pids,
                        self_pid,
                        owner_uid,
                        true,
                    );
                    return Err(CoreError::GoToolchainMissing { source });
                }
                Ok(None) => {}
            }
        }

        if let Some(status) = exit_status {
            let wait = Some(Duration::from_millis(2));
            if stdout_drain.poll_done(wait) && stderr_drain.poll_done(wait) {
                reap_linux_command_group(
                    child_pgid,
                    &owned_nonroot_pids,
                    self_pid,
                    owner_uid,
                    false,
                );
                return Ok(std::process::Output {
                    status,
                    stdout: stdout_drain.take_bytes(),
                    stderr: stderr_drain.take_bytes(),
                });
            }
        } else {
            let _ = stdout_drain.poll_done(None);
            let _ = stderr_drain.poll_done(None);
        }

        let direct_descendants = if exit_status.is_none() {
            collect_linux_descendants_from_roots(&[root_child_pid], owner_uid, &empty_prune)
        } else {
            Vec::new()
        };
        let direct_set: std::collections::BTreeSet<u32> =
            direct_descendants.iter().copied().collect();
        for &pid in &direct_descendants {
            if pid != root_child_pid {
                owned_nonroot_pids.insert(pid);
            }
        }

        // Scan `self_pid`'s other descendants for reparented pipe write-end holders: throttled
        // while the direct child is running, and immediate once the direct child exits with open
        // pipes so orphaned writers are caught without delay.
        let pipe_scan_interval = if exit_status.is_some() {
            if cached_pipe_holders.is_empty() {
                Duration::ZERO
            } else {
                Duration::from_millis(50)
            }
        } else {
            Duration::from_millis(250)
        };
        if last_pipe_scan.elapsed() >= pipe_scan_interval {
            cached_pipe_holders = collect_linux_pipe_holder_pids(
                &pipe_ids,
                self_pid,
                owner_uid,
                exit_status.is_none().then_some(root_child_pid),
                &direct_set,
            );
            last_pipe_scan = std::time::Instant::now();
        }
        let mut monitored = direct_descendants;
        if !cached_pipe_holders.is_empty() {
            let orphan_tree =
                collect_linux_descendants_from_roots(&cached_pipe_holders, owner_uid, &direct_set);
            for pid in orphan_tree {
                if !direct_set.contains(&pid) {
                    owned_nonroot_pids.insert(pid);
                    monitored.push(pid);
                }
            }
        }

        let indicators = find_linux_fifo_indicators(&monitored, &self_inherited_fifos, allow_wchan);
        let mut next_streaks = std::collections::BTreeMap::new();
        let mut triggered = false;
        for ind in indicators {
            let count = streaks.get(&ind).copied().unwrap_or(0).saturating_add(1);
            if count >= ind.required_consecutive_polls() {
                triggered = true;
            }
            next_streaks.insert(ind, count);
        }
        streaks = next_streaks;

        if triggered {
            terminate_linux_process_trees(
                &mut child,
                exit_status.is_some(),
                &pipe_ids,
                self_pid,
                owner_uid,
                &mut owned_nonroot_pids,
            );
            active_root_guard.release();
            finish_linux_drains_after_kill(
                &mut stdout_drain,
                &mut stderr_drain,
                &pipe_ids,
                self_pid,
                owner_uid,
                &mut owned_nonroot_pids,
            );
            reap_linux_command_group(child_pgid, &owned_nonroot_pids, self_pid, owner_uid, true);
            return Err(fifo_blocked_config_error());
        }

        std::thread::sleep(Duration::from_millis(fifo_guard_sleep_ms(
            !streaks.is_empty(),
            poll_count,
        )));
        poll_count = poll_count.saturating_add(1);
    }
}

#[cfg(any(target_os = "freebsd", test))]
fn parse_freebsd_ps_output(
    text: &str,
) -> (
    std::collections::BTreeMap<u32, u32>,
    std::collections::BTreeSet<u32>,
) {
    let mut ppid_map = std::collections::BTreeMap::new();
    let mut fifo_wchan_pids = std::collections::BTreeSet::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(proc_id_str), Some(parent_id_str)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(proc_id), Ok(parent_id)) =
            (proc_id_str.parse::<u32>(), parent_id_str.parse::<u32>())
        else {
            continue;
        };
        ppid_map.insert(proc_id, parent_id);
        if let Some(wchan) = fields.next() {
            if matches!(wchan, "fifoor" | "fifoow") {
                fifo_wchan_pids.insert(proc_id);
            }
        }
    }
    (ppid_map, fifo_wchan_pids)
}

#[cfg(any(target_os = "freebsd", test))]
fn parse_freebsd_procstat_named_fifos(bytes: &[u8]) -> Vec<(u32, u32, Vec<u8>, Vec<u8>)> {
    // Parse `/usr/bin/procstat -h -f <pids...>` raw lines:
    //   PID COMM FD T V FLAGS REF OFFSET PRO NAME
    // FreeBSD `procstat` reports FIFO descriptors as `T="f" V="-"` (and vnode FIFOs as `v f`).
    // Scanning for `<fd:digits> (f - | v f) <flags> <ref> <off> <pro> /...` avoids breaking on
    // spaces or non-UTF-8 bytes inside COMM or NAME and preserves FLAGS (`r-------` vs `rw------`).
    let mut out = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let tokens: Vec<&[u8]> = line
            .split(u8::is_ascii_whitespace)
            .filter(|tok| !tok.is_empty())
            .collect();
        if tokens.len() < 10 {
            continue;
        }
        let Some(pid) = tokens
            .first()
            .and_then(|tok| std::str::from_utf8(tok).ok())
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        for idx in 2..tokens.len().saturating_sub(7) {
            let (Some(&fd_tok), Some(&t_tok), Some(&v_tok), Some(&flags), Some(&name_tok)) = (
                tokens.get(idx),
                tokens.get(idx + 1),
                tokens.get(idx + 2),
                tokens.get(idx + 3),
                tokens.get(idx + 7),
            ) else {
                continue;
            };
            let is_fifo_type = (t_tok == b"f" && v_tok == b"-") || (t_tok == b"v" && v_tok == b"f");
            if !is_fifo_type {
                continue;
            }
            let Some(fd) = std::str::from_utf8(fd_tok)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let valid_flags = !flags.is_empty()
                && flags.iter().all(|b| {
                    matches!(
                        b,
                        b'r' | b'w' | b'n' | b'a' | b'l' | b'c' | b't' | b'd' | b'-'
                    )
                });
            if !valid_flags {
                continue;
            }
            if name_tok.starts_with(b"/") {
                let name = tokens
                    .get(idx + 7..)
                    .map_or_else(|| name_tok.to_vec(), |tail| tail.join(&b' '));
                out.push((pid, fd, flags.to_vec(), name));
                break;
            }
        }
    }
    out
}

#[cfg(any(target_os = "freebsd", test))]
fn parse_freebsd_fstat_pipe_pairs(text: &str) -> Vec<(u32, u32, String, String, String)> {
    // Parse `/usr/bin/fstat` pipe lines:
    //   USER CMD PID FD pipe <local_addr> <-> <peer_addr> <count> <mode>
    let mut out = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for idx in 3..tokens.len().saturating_sub(3) {
            let (
                Some(&pid_tok),
                Some(&fd_tok),
                Some(&pipe_tok),
                Some(&local_tok),
                Some(&arrow_tok),
                Some(&peer_tok),
            ) = (
                tokens.get(idx - 2),
                tokens.get(idx - 1),
                tokens.get(idx),
                tokens.get(idx + 1),
                tokens.get(idx + 2),
                tokens.get(idx + 3),
            )
            else {
                continue;
            };
            if pipe_tok != "pipe" || arrow_tok != "<->" {
                continue;
            }
            let Ok(pid) = pid_tok.parse::<u32>() else {
                continue;
            };
            let Ok(fd) = fd_tok.trim_end_matches('*').parse::<u32>() else {
                continue;
            };
            let mode = tokens.get(idx + 5).copied().unwrap_or("").to_string();
            out.push((pid, fd, local_tok.to_string(), peer_tok.to_string(), mode));
            break;
        }
    }
    out
}

#[cfg(target_os = "freebsd")]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum FreeBsdFifoIndicator {
    Wchan(u32),
    OpenNamedFifo { pid: u32, fd: u32, name: Vec<u8> },
}

#[cfg(target_os = "freebsd")]
fn freebsd_ps_snapshot() -> (
    std::collections::BTreeMap<u32, u32>,
    std::collections::BTreeSet<u32>,
) {
    let Ok(out) = Command::new("/bin/ps")
        .args(["-aHxo", "pid=,ppid=,wchan="])
        .output()
    else {
        return (
            std::collections::BTreeMap::new(),
            std::collections::BTreeSet::new(),
        );
    };
    parse_freebsd_ps_output(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "freebsd")]
fn freebsd_procstat_named_fifos(pids: &[u32]) -> Vec<(u32, u32, Vec<u8>, Vec<u8>)> {
    if pids.is_empty() {
        return Vec::new();
    }
    let mut cmd = Command::new("/usr/bin/procstat");
    cmd.args(["-h", "-f"]);
    for pid in pids {
        cmd.arg(pid.to_string());
    }
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    parse_freebsd_procstat_named_fifos(&out.stdout)
}

#[cfg(target_os = "freebsd")]
fn freebsd_pipe_holder_pids(expected_peer_pairs: &[(String, String)], self_pid: u32) -> Vec<u32> {
    if expected_peer_pairs.is_empty() {
        return Vec::new();
    }
    // FreeBSD `fstat -u` expects a login name rather than a numeric UID, so invoke `/usr/bin/fstat`
    // without `-u` and match our exact swapped kernel pipe write-end `(peer_addr, local_addr)`.
    let Ok(out) = Command::new("/usr/bin/fstat").output() else {
        return Vec::new();
    };
    let mut holders = std::collections::BTreeSet::new();
    for (pid, _, local_addr, peer_addr, mode) in
        parse_freebsd_fstat_pipe_pairs(&String::from_utf8_lossy(&out.stdout))
    {
        let writable = mode.is_empty() || mode.contains('w');
        if pid != self_pid
            && local_addr != peer_addr
            && writable
            && expected_peer_pairs
                .iter()
                .any(|(want_local, want_peer)| local_addr == *want_local && peer_addr == *want_peer)
        {
            holders.insert(pid);
        }
    }
    holders.into_iter().collect()
}

#[cfg(target_os = "freebsd")]
fn terminate_freebsd_process_trees(
    child: &mut std::process::Child,
    child_reaped: bool,
    expected_peer_pairs: &[(String, String)],
    self_pid: u32,
) {
    let root_pid = (!child_reaped).then_some(child.id());
    let mut visited_stop = std::collections::BTreeSet::new();
    let mut actually_stopped = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let (ppid_map, _) = freebsd_ps_snapshot();
        let mut roots = Vec::new();
        if let Some(rp) = root_pid {
            roots.push(rp);
        }
        let holders = freebsd_pipe_holder_pids(expected_peer_pairs, self_pid);
        roots.extend(holders.iter().copied());
        let owned = collect_descendants_from_ppid_map(&roots, &ppid_map);
        let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
        let holder_set: std::collections::BTreeSet<u32> = holders.into_iter().collect();
        let mut added = false;
        for &pid in &owned {
            if pid != self_pid && visited_stop.insert(pid) {
                added = true;
                if root_pid == Some(pid)
                    || holder_set.contains(&pid)
                    || ppid_map
                        .get(&pid)
                        .is_some_and(|parent_id| owned_set.contains(parent_id))
                {
                    signal_unix_pid(pid, rustix::process::Signal::STOP);
                    actually_stopped.insert(pid);
                }
            }
        }
        if !added {
            break;
        }
    }
    let (ppid_map, _) = freebsd_ps_snapshot();
    let mut roots = Vec::new();
    if let Some(rp) = root_pid {
        roots.push(rp);
    }
    let holders = freebsd_pipe_holder_pids(expected_peer_pairs, self_pid);
    roots.extend(holders.iter().copied());
    let owned = collect_descendants_from_ppid_map(&roots, &ppid_map);
    let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
    let holder_set: std::collections::BTreeSet<u32> = holders.into_iter().collect();
    let mut killed = std::collections::BTreeSet::new();
    for &pid in owned.iter().rev() {
        if pid == self_pid || root_pid == Some(pid) {
            continue;
        }
        if holder_set.contains(&pid)
            || ppid_map
                .get(&pid)
                .is_some_and(|parent_id| owned_set.contains(parent_id))
        {
            signal_unix_pid(pid, rustix::process::Signal::KILL);
            killed.insert(pid);
        }
    }
    if let Some(rp) = root_pid {
        let _ = child.kill();
        let _ = child.wait();
        killed.insert(rp);
    }
    for pid in actually_stopped {
        if !killed.contains(&pid) {
            signal_unix_pid(pid, rustix::process::Signal::CONT);
        }
    }
}

#[cfg(target_os = "freebsd")]
#[allow(clippy::too_many_lines)]
fn run_command_with_freebsd_fifo_guard(
    mut cmd: Command,
) -> Result<std::process::Output, CoreError> {
    use std::os::fd::AsRawFd;

    let self_pid = std::process::id();
    let self_inherited_fifos: std::collections::BTreeSet<(u32, Vec<u8>, Vec<u8>)> =
        freebsd_procstat_named_fifos(&[self_pid])
            .into_iter()
            .filter_map(|(_, fd, flags, name)| (fd >= 3).then_some((fd, flags, name)))
            .collect();

    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|source| CoreError::GoToolchainMissing { source })?;

    let mut pipe_fds = Vec::with_capacity(2);
    for raw_fd in [
        child.stdout.as_ref().map(AsRawFd::as_raw_fd),
        child.stderr.as_ref().map(AsRawFd::as_raw_fd),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(fd) = u32::try_from(raw_fd) {
            pipe_fds.push(fd);
        }
    }
    let expected_peer_pairs: Vec<(String, String)> = Command::new("/usr/bin/fstat")
        .args(["-p", &self_pid.to_string()])
        .output()
        .ok()
        .map_or_else(Vec::new, |out| {
            parse_freebsd_fstat_pipe_pairs(&String::from_utf8_lossy(&out.stdout))
                .into_iter()
                .filter_map(|(pid, fd, local_addr, peer_addr, _)| {
                    (pid == self_pid && pipe_fds.contains(&fd)).then_some((peer_addr, local_addr))
                })
                .collect()
        });

    let mut stdout_drain = match PipeDrain::spawn(child.stdout.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_freebsd_process_trees(&mut child, false, &expected_peer_pairs, self_pid);
            return Err(CoreError::Io {
                message: format!("failed to spawn stdout drain thread for Go subprocess: {source}"),
            });
        }
    };
    let mut stderr_drain = match PipeDrain::spawn(child.stderr.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_freebsd_process_trees(&mut child, false, &expected_peer_pairs, self_pid);
            let _ = stdout_drain.finish_blocking();
            return Err(CoreError::Io {
                message: format!("failed to spawn stderr drain thread for Go subprocess: {source}"),
            });
        }
    };

    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut observed: std::collections::BTreeSet<FreeBsdFifoIndicator> =
        std::collections::BTreeSet::new();
    let mut cached_pipe_holders: Vec<u32> = Vec::new();
    let mut last_pipe_scan = std::time::Instant::now();
    let mut poll_count: u32 = 0;

    loop {
        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exit_status = Some(status),
                Err(source) => {
                    terminate_freebsd_process_trees(
                        &mut child,
                        false,
                        &expected_peer_pairs,
                        self_pid,
                    );
                    let _ = stdout_drain.poll_done(Some(Duration::from_millis(50)));
                    let _ = stderr_drain.poll_done(Some(Duration::from_millis(50)));
                    return Err(CoreError::GoToolchainMissing { source });
                }
                Ok(None) => {}
            }
        }
        if let Some(status) = exit_status {
            let wait = Some(Duration::from_millis(2));
            if stdout_drain.poll_done(wait) && stderr_drain.poll_done(wait) {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout_drain.take_bytes(),
                    stderr: stderr_drain.take_bytes(),
                });
            }
        } else {
            let _ = stdout_drain.poll_done(None);
            let _ = stderr_drain.poll_done(None);
        }

        let (ppid_map, wchan_pids) = freebsd_ps_snapshot();
        let mut roots = Vec::new();
        if exit_status.is_none() {
            roots.push(child.id());
        }
        if exit_status.is_some() || last_pipe_scan.elapsed() >= Duration::from_millis(500) {
            cached_pipe_holders = freebsd_pipe_holder_pids(&expected_peer_pairs, self_pid);
            last_pipe_scan = std::time::Instant::now();
        }
        roots.extend(cached_pipe_holders.iter().copied());
        let monitored = collect_descendants_from_ppid_map(&roots, &ppid_map);
        let mut current = std::collections::BTreeSet::new();
        for &pid in &monitored {
            if wchan_pids.contains(&pid) {
                current.insert(FreeBsdFifoIndicator::Wchan(pid));
            }
        }
        for (pid, fd, flags, name) in freebsd_procstat_named_fifos(&monitored) {
            if !self_inherited_fifos.contains(&(fd, flags, name.clone())) {
                current.insert(FreeBsdFifoIndicator::OpenNamedFifo { pid, fd, name });
            }
        }
        if current.iter().any(|ind| observed.contains(ind)) {
            terminate_freebsd_process_trees(
                &mut child,
                exit_status.is_some(),
                &expected_peer_pairs,
                self_pid,
            );
            for _ in 0..25 {
                if stdout_drain.poll_done(Some(Duration::from_millis(5)))
                    && stderr_drain.poll_done(Some(Duration::from_millis(5)))
                {
                    break;
                }
            }
            return Err(fifo_blocked_config_error());
        }
        observed = current;
        std::thread::sleep(Duration::from_millis(fifo_guard_sleep_ms(
            !observed.is_empty(),
            poll_count,
        )));
        poll_count = poll_count.saturating_add(1);
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacOsLsofRecord {
    pid: u32,
    fd: u32,
    access: Vec<u8>,
    file_type: Vec<u8>,
    device: Vec<u8>,
    inode: Option<u64>,
    name: Vec<u8>,
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_ps_output(
    text: &str,
) -> (
    std::collections::BTreeMap<u32, u32>,
    std::collections::BTreeMap<u32, String>,
) {
    let mut ppid_map = std::collections::BTreeMap::new();
    let mut cpu_map = std::collections::BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(proc_id_str), Some(parent_id_str), Some(cpu_s)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(proc_id), Ok(parent_id)) =
            (proc_id_str.parse::<u32>(), parent_id_str.parse::<u32>())
        else {
            continue;
        };
        ppid_map.insert(proc_id, parent_id);
        cpu_map.insert(proc_id, cpu_s.to_string());
    }
    (ppid_map, cpu_map)
}

#[cfg(any(target_os = "macos", test))]
#[allow(clippy::too_many_arguments)]
fn flush_macos_lsof_record(
    out: &mut Vec<MacOsLsofRecord>,
    pid: Option<u32>,
    fd: &mut Option<u32>,
    access: &mut Vec<u8>,
    file_type: &mut Vec<u8>,
    device: &mut Vec<u8>,
    inode: &mut Option<u64>,
    name: &mut Vec<u8>,
) {
    if let (Some(pid), Some(fd_num)) = (pid, fd.take()) {
        out.push(MacOsLsofRecord {
            pid,
            fd: fd_num,
            access: std::mem::take(access),
            file_type: std::mem::take(file_type),
            device: std::mem::take(device),
            inode: inode.take(),
            name: std::mem::take(name),
        });
    } else {
        *fd = None;
        access.clear();
        file_type.clear();
        device.clear();
        *inode = None;
        name.clear();
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_lsof_records(bytes: &[u8]) -> Vec<MacOsLsofRecord> {
    let mut out = Vec::new();
    let mut cur_pid: Option<u32> = None;
    let mut cur_fd: Option<u32> = None;
    let mut cur_access = Vec::new();
    let mut cur_type = Vec::new();
    let mut cur_dev = Vec::new();
    let mut cur_ino = None;
    let mut cur_name = Vec::new();

    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some((&tag, rest)) = line.split_first() else {
            continue;
        };
        match tag {
            b'p' => {
                flush_macos_lsof_record(
                    &mut out,
                    cur_pid,
                    &mut cur_fd,
                    &mut cur_access,
                    &mut cur_type,
                    &mut cur_dev,
                    &mut cur_ino,
                    &mut cur_name,
                );
                cur_pid = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok());
            }
            b'f' => {
                flush_macos_lsof_record(
                    &mut out,
                    cur_pid,
                    &mut cur_fd,
                    &mut cur_access,
                    &mut cur_type,
                    &mut cur_dev,
                    &mut cur_ino,
                    &mut cur_name,
                );
                cur_fd = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok());
            }
            b'a' => cur_access = rest.to_vec(),
            b't' => cur_type = rest.to_vec(),
            b'd' => cur_dev = rest.to_vec(),
            b'i' => {
                cur_ino = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok());
            }
            b'n' => cur_name = rest.to_vec(),
            _ => {}
        }
    }
    flush_macos_lsof_record(
        &mut out,
        cur_pid,
        &mut cur_fd,
        &mut cur_access,
        &mut cur_type,
        &mut cur_dev,
        &mut cur_ino,
        &mut cur_name,
    );
    out
}

#[cfg(any(target_os = "macos", test))]
fn macos_sample_indicates_blocking_open(output: &str) -> bool {
    for line in output.lines() {
        let trimmed = line.trim_start_matches([' ', '\t', '+', '!', ':', '|']);
        let mut fields = trimmed.split_whitespace();
        let (Some(count_s), Some(sym)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(count) = count_s.parse::<u32>() else {
            continue;
        };
        if count >= 200
            && matches!(
                sym,
                "open"
                    | "__open"
                    | "_open"
                    | "open_nocancel"
                    | "__open_nocancel"
                    | "openat"
                    | "__openat"
                    | "_openat"
                    | "openat_nocancel"
                    | "__openat_nocancel"
                    | "fifo_open"
            )
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn macos_ps_snapshot() -> (
    std::collections::BTreeMap<u32, u32>,
    std::collections::BTreeMap<u32, String>,
) {
    let Ok(out) = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,cputime="])
        .output()
    else {
        return (
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
        );
    };
    parse_macos_ps_output(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "macos")]
fn macos_lsof_for_pids(pids: &[u32]) -> Vec<MacOsLsofRecord> {
    if pids.is_empty() {
        return Vec::new();
    }
    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Command::new("/usr/sbin/lsof")
        .args(["-n", "-P", "-F", "pftdain", "-a", "-p", &pid_list])
        .output()
    else {
        return Vec::new();
    };
    parse_macos_lsof_records(&out.stdout)
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MacOsInheritedFifo {
    fd: u32,
    access: Vec<u8>,
    inode: Option<u64>,
    name: Vec<u8>,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MacOsOpenFifo {
    pid: u32,
    fd: u32,
    inode: Option<u64>,
    name: Vec<u8>,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacOsPipeEndpoint {
    device: Vec<u8>,
    peer: Vec<u8>,
}

#[cfg(target_os = "macos")]
struct MacOsSampleReportFile {
    path: PathBuf,
}

#[cfg(target_os = "macos")]
impl MacOsSampleReportFile {
    fn create_private() -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;

        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base_dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = base_dir.join(format!("gnr8-sample-{pid}-{seq}-{nanos}.txt"));
            if std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .is_ok()
            {
                return Some(Self { path });
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacOsSampleReportFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(target_os = "macos")]
fn macos_pipe_holder_pids(
    self_pipe_endpoints: &[MacOsPipeEndpoint],
    self_pid: u32,
    owner_uid: u32,
) -> Vec<u32> {
    if self_pipe_endpoints.is_empty() {
        return Vec::new();
    }
    let Ok(out) = Command::new("/usr/sbin/lsof")
        .args([
            "-n",
            "-P",
            "-F",
            "pftdan",
            "-a",
            "-u",
            &owner_uid.to_string(),
        ])
        .output()
    else {
        return Vec::new();
    };
    let mut holders = std::collections::BTreeSet::new();
    for rec in parse_macos_lsof_records(&out.stdout) {
        if rec.pid == self_pid || rec.file_type != b"PIPE" || rec.access == b"r" {
            continue;
        }
        let rec_peer = rec.name.strip_prefix(b"->").unwrap_or(&[]);
        let matches_ours = self_pipe_endpoints.iter().any(|endpoint| {
            (!endpoint.device.is_empty() && rec_peer == endpoint.device.as_slice())
                || (!endpoint.peer.is_empty() && rec.device == endpoint.peer)
        });
        if matches_ours {
            holders.insert(rec.pid);
        }
    }
    holders.into_iter().collect()
}

#[cfg(target_os = "macos")]
fn terminate_macos_process_trees(
    child: &mut std::process::Child,
    child_reaped: bool,
    self_pipe_endpoints: &[MacOsPipeEndpoint],
    self_pid: u32,
    owner_uid: u32,
) {
    let root_pid = (!child_reaped).then_some(child.id());
    let mut visited_stop = std::collections::BTreeSet::new();
    let mut actually_stopped = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let (ppid_map, _) = macos_ps_snapshot();
        let mut roots = Vec::new();
        if let Some(rp) = root_pid {
            roots.push(rp);
        }
        let holders = macos_pipe_holder_pids(self_pipe_endpoints, self_pid, owner_uid);
        roots.extend(holders.iter().copied());
        let owned = collect_descendants_from_ppid_map(&roots, &ppid_map);
        let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
        let holder_set: std::collections::BTreeSet<u32> = holders.into_iter().collect();
        let mut added = false;
        for &pid in &owned {
            if pid != self_pid && visited_stop.insert(pid) {
                added = true;
                if root_pid == Some(pid)
                    || holder_set.contains(&pid)
                    || ppid_map
                        .get(&pid)
                        .is_some_and(|parent_id| owned_set.contains(parent_id))
                {
                    signal_unix_pid(pid, rustix::process::Signal::STOP);
                    actually_stopped.insert(pid);
                }
            }
        }
        if !added {
            break;
        }
    }
    let (ppid_map, _) = macos_ps_snapshot();
    let mut roots = Vec::new();
    if let Some(rp) = root_pid {
        roots.push(rp);
    }
    let holders = macos_pipe_holder_pids(self_pipe_endpoints, self_pid, owner_uid);
    roots.extend(holders.iter().copied());
    let owned = collect_descendants_from_ppid_map(&roots, &ppid_map);
    let owned_set: std::collections::BTreeSet<u32> = owned.iter().copied().collect();
    let holder_set: std::collections::BTreeSet<u32> = holders.into_iter().collect();
    let mut killed = std::collections::BTreeSet::new();
    for &pid in owned.iter().rev() {
        if pid == self_pid || root_pid == Some(pid) {
            continue;
        }
        if holder_set.contains(&pid)
            || ppid_map
                .get(&pid)
                .is_some_and(|parent_id| owned_set.contains(parent_id))
        {
            signal_unix_pid(pid, rustix::process::Signal::KILL);
            killed.insert(pid);
        }
    }
    if let Some(rp) = root_pid {
        let _ = child.kill();
        let _ = child.wait();
        killed.insert(rp);
    }
    for pid in actually_stopped {
        if !killed.contains(&pid) {
            signal_unix_pid(pid, rustix::process::Signal::CONT);
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_lines)]
fn run_command_with_macos_fifo_guard(mut cmd: Command) -> Result<std::process::Output, CoreError> {
    use std::os::fd::AsRawFd;

    let self_pid = std::process::id();
    let owner_uid = store::current_euid();
    let self_inherited_fifos: std::collections::BTreeSet<MacOsInheritedFifo> =
        macos_lsof_for_pids(&[self_pid])
            .into_iter()
            .filter_map(|rec| {
                (rec.fd >= 3 && rec.file_type == b"FIFO" && rec.name.starts_with(b"/")).then_some(
                    MacOsInheritedFifo {
                        fd: rec.fd,
                        access: rec.access,
                        inode: rec.inode,
                        name: rec.name,
                    },
                )
            })
            .collect();

    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|source| CoreError::GoToolchainMissing { source })?;

    let mut pipe_fds = Vec::with_capacity(2);
    for raw_fd in [
        child.stdout.as_ref().map(AsRawFd::as_raw_fd),
        child.stderr.as_ref().map(AsRawFd::as_raw_fd),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(fd) = u32::try_from(raw_fd) {
            pipe_fds.push(fd);
        }
    }
    let self_pipe_endpoints: Vec<MacOsPipeEndpoint> = macos_lsof_for_pids(&[self_pid])
        .into_iter()
        .filter_map(|rec| {
            (rec.file_type == b"PIPE" && pipe_fds.contains(&rec.fd)).then(|| {
                let peer = rec
                    .name
                    .strip_prefix(b"->")
                    .map_or_else(Vec::new, <[u8]>::to_vec);
                MacOsPipeEndpoint {
                    device: rec.device,
                    peer,
                }
            })
        })
        .collect();

    let mut stdout_drain = match PipeDrain::spawn(child.stdout.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_macos_process_trees(
                &mut child,
                false,
                &self_pipe_endpoints,
                self_pid,
                owner_uid,
            );
            return Err(CoreError::Io {
                message: format!("failed to spawn stdout drain thread for Go subprocess: {source}"),
            });
        }
    };
    let mut stderr_drain = match PipeDrain::spawn(child.stderr.take()) {
        Ok(drain) => drain,
        Err(source) => {
            terminate_macos_process_trees(
                &mut child,
                false,
                &self_pipe_endpoints,
                self_pid,
                owner_uid,
            );
            let _ = stdout_drain.finish_blocking();
            return Err(CoreError::Io {
                message: format!("failed to spawn stderr drain thread for Go subprocess: {source}"),
            });
        }
    };

    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut observed_fifos: std::collections::BTreeSet<MacOsOpenFifo> =
        std::collections::BTreeSet::new();
    let mut last_cpu: std::collections::BTreeMap<u32, (String, u32)> =
        std::collections::BTreeMap::new();
    let mut cached_pipe_holders: Vec<u32> = Vec::new();
    let mut last_pipe_scan = std::time::Instant::now();
    let mut poll_count: u32 = 0;

    loop {
        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exit_status = Some(status),
                Err(source) => {
                    terminate_macos_process_trees(
                        &mut child,
                        false,
                        &self_pipe_endpoints,
                        self_pid,
                        owner_uid,
                    );
                    let _ = stdout_drain.poll_done(Some(Duration::from_millis(50)));
                    let _ = stderr_drain.poll_done(Some(Duration::from_millis(50)));
                    return Err(CoreError::GoToolchainMissing { source });
                }
                Ok(None) => {}
            }
        }
        if let Some(status) = exit_status {
            let wait = Some(Duration::from_millis(2));
            if stdout_drain.poll_done(wait) && stderr_drain.poll_done(wait) {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout_drain.take_bytes(),
                    stderr: stderr_drain.take_bytes(),
                });
            }
        } else {
            let _ = stdout_drain.poll_done(None);
            let _ = stderr_drain.poll_done(None);
        }

        let (ppid_map, cpu_map) = macos_ps_snapshot();
        let mut roots = Vec::new();
        if exit_status.is_none() {
            roots.push(child.id());
        }
        if exit_status.is_some() || last_pipe_scan.elapsed() >= Duration::from_millis(500) {
            cached_pipe_holders = macos_pipe_holder_pids(&self_pipe_endpoints, self_pid, owner_uid);
            last_pipe_scan = std::time::Instant::now();
        }
        roots.extend(cached_pipe_holders.iter().copied());
        let monitored = collect_descendants_from_ppid_map(&roots, &ppid_map);

        let mut current_fifos = std::collections::BTreeSet::new();
        for rec in macos_lsof_for_pids(&monitored) {
            if rec.file_type == b"FIFO" && rec.name.starts_with(b"/") {
                let inherited_key = MacOsInheritedFifo {
                    fd: rec.fd,
                    access: rec.access,
                    inode: rec.inode,
                    name: rec.name.clone(),
                };
                if !self_inherited_fifos.contains(&inherited_key) {
                    current_fifos.insert(MacOsOpenFifo {
                        pid: rec.pid,
                        fd: rec.fd,
                        inode: rec.inode,
                        name: rec.name,
                    });
                }
            }
        }

        let mut triggered = current_fifos
            .iter()
            .any(|item| observed_fifos.contains(item));
        observed_fifos = current_fifos;

        if !triggered {
            let mut stalled_pids = Vec::new();
            for &pid in &monitored {
                if let Some(cpu) = cpu_map.get(&pid) {
                    let next_streak = match last_cpu.get(&pid) {
                        Some((prev, n)) if prev == cpu => n.saturating_add(1),
                        _ => 1,
                    };
                    if next_streak >= 6 {
                        stalled_pids.push(pid);
                        last_cpu.insert(pid, (cpu.clone(), 0));
                    } else {
                        last_cpu.insert(pid, (cpu.clone(), next_streak));
                    }
                }
            }
            for pid in stalled_pids {
                if let Some(report) = MacOsSampleReportFile::create_private() {
                    if Command::new("/usr/bin/sample")
                        .arg(pid.to_string())
                        .args(["1", "-mayDie", "-file"])
                        .arg(&report.path)
                        .output()
                        .is_ok()
                    {
                        if let Ok(raw) = std::fs::read(&report.path) {
                            if macos_sample_indicates_blocking_open(&String::from_utf8_lossy(&raw))
                            {
                                triggered = true;
                                break;
                            }
                        }
                    }
                }
            }
        }

        if triggered {
            terminate_macos_process_trees(
                &mut child,
                exit_status.is_some(),
                &self_pipe_endpoints,
                self_pid,
                owner_uid,
            );
            for _ in 0..25 {
                if stdout_drain.poll_done(Some(Duration::from_millis(5)))
                    && stderr_drain.poll_done(Some(Duration::from_millis(5)))
                {
                    break;
                }
            }
            return Err(fifo_blocked_config_error());
        }

        std::thread::sleep(Duration::from_millis(fifo_guard_sleep_ms(
            !observed_fifos.is_empty(),
            poll_count,
        )));
        poll_count = poll_count.saturating_add(1);
    }
}

fn snapshot_goenv_file(goenv: &std::ffi::OsStr, target_dir: &str) -> GoEnvSnapshot {
    if goenv.is_empty() || goenv == std::ffi::OsStr::new("off") {
        return GoEnvSnapshot::Off;
    }
    let path = resolve_relative_to(target_dir, PathBuf::from(goenv));
    match std::fs::metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return GoEnvSnapshot::Off,
        Ok(meta) if !meta.is_file() && !meta.is_dir() => return GoEnvSnapshot::SpecialFile,
        Ok(meta) if meta.is_file() && meta.len() <= MAX_GOENV_SNAPSHOT_BYTES => {}
        _ => return GoEnvSnapshot::Unbounded,
    }
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        use std::io::Read;

        let Ok(fd) = openat(
            CWD,
            &path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return GoEnvSnapshot::Unbounded;
        };
        let file = std::fs::File::from(fd);
        let Ok(fd_meta) = file.metadata() else {
            return GoEnvSnapshot::Unbounded;
        };
        if !fd_meta.is_file() {
            return if fd_meta.is_dir() {
                GoEnvSnapshot::Unbounded
            } else {
                GoEnvSnapshot::SpecialFile
            };
        }
        if fd_meta.len() > MAX_GOENV_SNAPSHOT_BYTES {
            return GoEnvSnapshot::Unbounded;
        }
        let mut bytes = Vec::new();
        if file
            .take(MAX_GOENV_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_GOENV_SNAPSHOT_BYTES
        {
            return GoEnvSnapshot::Unbounded;
        }
        GoEnvSnapshot::Bytes(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::read(&path).map_or(GoEnvSnapshot::Unbounded, |bytes| {
            if bytes.len() as u64 <= MAX_GOENV_SNAPSHOT_BYTES {
                GoEnvSnapshot::Bytes(bytes)
            } else {
                GoEnvSnapshot::Unbounded
            }
        })
    }
}

#[derive(Debug)]
struct GoToolchain {
    /// `GOVERSION` alone — the toolchain name the `goextract` build is pinned to.
    version: String,
    /// The caller's effective `GOTOOLCHAIN` selection policy, with an unset selection resolved to
    /// the documented default [`GO_TOOLCHAIN_DEFAULT`] rather than left empty.
    selection: String,
    /// Host OS and architecture (`GOHOSTOS`, `GOHOSTARCH`) so `goextract` is always compiled as a
    /// pure-Go host executable even when the caller cross-compiles a target module via `GOOS`/`GOARCH`.
    host_os: String,
    host_arch: String,
    /// Target `GOOS`, `GOARCH`, `CGO_ENABLED`, and effective `GOFLAGS` from `go env -json`.
    target_os: String,
    target_arch: String,
    cgo_enabled: String,
    raw_goflags: String,
    /// The target-relevant [`GO_ENV_SETTINGS`] reading for source-analysis caching (including
    /// normalized `GOFLAGS`, `GOEXPERIMENT`, `GOFIPS140`, `GO111MODULE`, `CGO_ENABLED`, and all Go
    /// architecture feature build-tag settings), with each value unambiguously escaped so embedded
    /// newlines or non-ASCII whitespace can never collide across settings.
    identity: String,
    /// The subset of [`GO_ENV_SETTINGS`] that affects the isolated pure-Go host `goextract` build
    /// (`GOVERSION`, `GOHOSTOS`, `GOHOSTARCH`, `GOTOOLCHAIN`).
    helper_identity: String,
    /// Download, VCS, and module-cache settings read from the user's effective Go environment
    /// (including `go env -w` files) and forwarded explicitly to the isolated `GOENV=off` helper
    /// build so corporate proxies, private modules, `GOVCS`, and custom caches keep working
    /// without affecting `helper_identity`.
    helper_download_env: Vec<(&'static str, String)>,
    /// The target toolchain's `GOROOT` (passed to `goextract --goroot` so standard-library
    /// packages are excluded from `loaded_package_dirs` without calling deprecated
    /// `runtime.GOROOT()`). Excluded from cache identity keys.
    goroot: String,
    /// The target toolchain's `GOMODCACHE` (passed to `goextract --gomodcache` so versioned
    /// immutable remote module-cache directories are excluded from `loaded_package_dirs` while
    /// vendored and local directories are always reported). Excluded from cache identity keys.
    gomodcache: String,
    /// The target toolchain's effective `GOWORK` reading (empty or `"off"` when no Go workspace
    /// governs the target; otherwise a workspace path, including one configured via `go env -w`).
    /// Excluded from cache identity keys.
    gowork: String,
    /// The target toolchain's effective `GOMOD` path (e.g. `<scope>/go.mod`, or `/dev/null` / `""`
    /// when Go ignores `go.mod` at a system temp root or in GOPATH mode). Excluded from cache
    /// identity keys; verified against the discovered module root before accepting a cache key.
    gomod: Option<String>,
    /// Whether the target's effective `GOFLAGS` (from env or `go env -w`) configures external
    /// remapping/override flags (`-overlay`, `-modfile`, `-toolexec`, `-C`) or malformed quoting.
    /// Excluded from cache identity keys (active flags decline Go source caching).
    has_uncacheable_goflags: bool,
    /// Whether the target's effective cgo / C-compiler environment (from env or `GOENV`) sets
    /// non-default flags (such as `CGO_CFLAGS=-include ...`) while `CGO_ENABLED != "0"`.
    /// Excluded from cache identity keys (active flags decline Go source caching).
    has_uncacheable_cgo_env: bool,
    /// The target toolchain's effective `GOENV` path (raw OS filename bytes on Unix; empty when
    /// `GOENV=off`). Excluded from cache identity keys; used to pin `goextract` and revalidate
    /// against concurrent `GOENV` edits.
    goenv: std::ffi::OsString,
    /// Exact bytes of `goenv` captured at probe time (or `Off`/`Unbounded`/`SpecialFile`).
    goenv_snapshot: GoEnvSnapshot,
    /// BLAKE3 hex content digest of the verified native `go` executable (`GOROOT/bin/go`).
    go_binary_digest: String,
}

/// All Go architecture feature build-tag settings (`go help buildconstraint`).
const GO_ARCH_FEATURE_SETTINGS: [&str; 9] = [
    "GO386",
    "GOAMD64",
    "GOARM",
    "GOARM64",
    "GOMIPS",
    "GOMIPS64",
    "GOPPC64",
    "GORISCV64",
    "GOWASM",
];

/// The `go env -json` settings that decide a Go extraction and host helper build.
///
/// Read as JSON so embedded newlines and Unicode whitespace inside values (such as `GOFLAGS`) are
/// preserved verbatim instead of being split or trimmed as lines.
const GO_ENV_SETTINGS: [&str; 20] = [
    "GOVERSION",
    "GOOS",
    "GOARCH",
    "GOHOSTOS",
    "GOHOSTARCH",
    "GOFLAGS",
    "GOEXPERIMENT",
    "GOFIPS140",
    "GO111MODULE",
    "CGO_ENABLED",
    "GOTOOLCHAIN",
    "GO386",
    "GOAMD64",
    "GOARM",
    "GOARM64",
    "GOMIPS",
    "GOMIPS64",
    "GOPPC64",
    "GORISCV64",
    "GOWASM",
];

/// Download, VCS, and cache settings forwarded into the `GOENV=off` helper build so users who
/// configured proxies, VCS policy, or caches via `go env -w` can still fetch `goextract`'s
/// dependencies and toolchains.
const GO_HELPER_DOWNLOAD_ENV_SETTINGS: [&str; 13] = [
    "GOPROXY",
    "GOPRIVATE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOSUMDB",
    "GOINSECURE",
    "GOVCS",
    "GOMODCACHE",
    "GOCACHE",
    "GOCACHEPROG",
    "GOTMPDIR",
    "GOPATH",
    "GOAUTH",
];

/// Non-costly cgo/compiler settings inspected in the primary `go env -json` probe.
///
/// Crucially excludes Go's `ExtraEnvVarsCostly` flag variables (`CGO_CFLAGS`, `CGO_CPPFLAGS`,
/// `CGO_CXXFLAGS`, `CGO_FFLAGS`, `CGO_LDFLAGS`, `PKG_CONFIG`), because `go env` parses those even
/// when `CGO_ENABLED=0` and panics on malformed quoting that `go list` ignores under `CGO_ENABLED=0`.
const GO_CGO_NONCOSTLY_GUARD_SETTINGS: [&str; 14] = [
    "CC",
    "CXX",
    "AR",
    "GCCGO",
    "CGO_CFLAGS_ALLOW",
    "CGO_CFLAGS_DISALLOW",
    "CGO_CPPFLAGS_ALLOW",
    "CGO_CPPFLAGS_DISALLOW",
    "CGO_CXXFLAGS_ALLOW",
    "CGO_CXXFLAGS_DISALLOW",
    "CGO_FFLAGS_ALLOW",
    "CGO_FFLAGS_DISALLOW",
    "CGO_LDFLAGS_ALLOW",
    "CGO_LDFLAGS_DISALLOW",
];

/// Costly cgo flag / pkg-config settings probed ONLY when effective `CGO_ENABLED != "0"`.
const GO_CGO_COSTLY_GUARD_SETTINGS: [&str; 6] = [
    "CGO_CFLAGS",
    "CGO_CPPFLAGS",
    "CGO_CXXFLAGS",
    "CGO_FFLAGS",
    "CGO_LDFLAGS",
    "PKG_CONFIG",
];

/// Process environment variables read directly by C compilers (GCC/Clang/Xcode `xcrun`) that can
/// alter header resolution, inject flags, or select toolchains during cgo preprocessing without
/// appearing in `go env`.
const C_COMPILER_INCLUDE_ENV_VARS: [&str; 19] = [
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "OBJCPLUS_INCLUDE_PATH",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "GCC_COMPARE_DEBUG",
    "DEPENDENCIES_OUTPUT",
    "SUNPRO_DEPENDENCIES",
    "LIBRARY_PATH",
    "LPATH",
    "CCC_OVERRIDE_OPTIONS",
    "CLANG_CONFIG_PATH",
    "CLANG_CONFIG_FILE_USER_DIR",
    "CLANG_CONFIG_FILE_SYSTEM_DIR",
    "SDKROOT",
    "DEVELOPER_DIR",
    "TOOLCHAINS",
];

fn go_default_cc(goos: &str) -> &'static str {
    if matches!(goos, "darwin" | "ios" | "freebsd" | "openbsd") {
        "clang"
    } else {
        "gcc"
    }
}

fn go_default_cxx(goos: &str) -> &'static str {
    if matches!(goos, "darwin" | "ios" | "freebsd" | "openbsd") {
        "clang++"
    } else {
        "g++"
    }
}

fn cgo_costly_flags_decline_source_cache(
    env_map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let get = |name: &str| -> &str {
        env_map
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    for name in ["CGO_CFLAGS", "CGO_CXXFLAGS", "CGO_FFLAGS", "CGO_LDFLAGS"] {
        let val = get(name);
        if !val.is_empty() && val != "-O2 -g" {
            return true;
        }
    }
    if !get("CGO_CPPFLAGS").is_empty() {
        return true;
    }
    let pkg_config = get("PKG_CONFIG");
    !pkg_config.is_empty() && pkg_config != "pkg-config"
}

fn cgo_env_declines_source_cache(
    goos: &str,
    cgo_enabled: &str,
    env_map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    if cgo_enabled == "0" {
        return false;
    }
    let get = |name: &str| -> &str {
        env_map
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    let cc = get("CC");
    if !cc.is_empty() && cc != go_default_cc(goos) {
        return true;
    }
    let cxx = get("CXX");
    if !cxx.is_empty() && cxx != go_default_cxx(goos) {
        return true;
    }
    let ar = get("AR");
    if !ar.is_empty() && ar != "ar" {
        return true;
    }
    let gccgo = get("GCCGO");
    if !gccgo.is_empty() && gccgo != "gccgo" {
        return true;
    }
    for name in [
        "CGO_CFLAGS_ALLOW",
        "CGO_CFLAGS_DISALLOW",
        "CGO_CPPFLAGS_ALLOW",
        "CGO_CPPFLAGS_DISALLOW",
        "CGO_CXXFLAGS_ALLOW",
        "CGO_CXXFLAGS_DISALLOW",
        "CGO_FFLAGS_ALLOW",
        "CGO_FFLAGS_DISALLOW",
        "CGO_LDFLAGS_ALLOW",
        "CGO_LDFLAGS_DISALLOW",
    ] {
        if !get(name).is_empty() {
            return true;
        }
    }
    cgo_costly_flags_decline_source_cache(env_map)
}

/// Lexically clean a path matching Go's `filepath.Clean` component semantics (`a/b/..` -> `a`,
/// dropping `.`, clamping `..` at an absolute root, and preserving raw non-UTF-8 `OsStr` bytes).
pub(crate) fn lexical_clean_path(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut prefix: Option<std::ffi::OsString> = None;
    let mut has_root = false;
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_os_string());
            }
            Component::RootDir => {
                has_root = true;
                stack.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = stack.last() {
                    if last != std::ffi::OsStr::new("..") {
                        stack.pop();
                        continue;
                    }
                }
                if !has_root {
                    stack.push(std::ffi::OsString::from(".."));
                }
            }
            Component::Normal(part) => {
                stack.push(part.to_os_string());
            }
        }
    }
    let mut out = PathBuf::new();
    if let Some(p) = prefix {
        out.push(p);
    }
    if has_root {
        out.push(Component::RootDir.as_os_str());
    }
    for part in stack {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum PathLookup {
    Found(PathBuf),
    Missing,
    AmbiguousEntryPrecedes,
}

#[cfg(unix)]
fn find_executable_on_path(name: &str, path_env: &std::ffi::OsStr) -> PathLookup {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;
    if path_env.is_empty() {
        return PathLookup::Missing;
    }
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty()
            || !dir.is_absolute()
            || dir.components().any(|c| matches!(c, Component::ParentDir))
        {
            // Relative, empty, or `..`-bearing `PATH` entries can diverge between lexical
            // (`go` `exec.LookPath` / `filepath.Join`) and physical filesystem resolution, so
            // refuse to accept any later match as authoritative.
            return PathLookup::AmbiguousEntryPrecedes;
        }
        let cleaned = lexical_clean_path(&dir);
        let candidate = cleaned.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            let any_exec_bit = (meta.permissions().mode() & 0o111) != 0;
            let can_exec = rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_ok();
            if !meta.is_dir() && (any_exec_bit || can_exec) {
                if meta.is_file() && any_exec_bit && can_exec {
                    return PathLookup::Found(candidate);
                }
                // Executable non-directory special file (such as an executable FIFO) or
                // mode/access disagreement (such as `0o001`/`0o010` owned by the current user,
                // ACL/root-executable `0o644`, or a `noexec` mount): Go's `exec.LookPath` and
                // `execve` disagree on whether this entry is selected; never skip past or open it.
                return PathLookup::AmbiguousEntryPrecedes;
            }
        }
    }
    PathLookup::Missing
}

#[cfg(unix)]
fn has_known_compiler_wrapper_name(path: &std::path::Path) -> bool {
    let Some(stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
        return true;
    };
    let lower = stem.to_ascii_lowercase();
    ["ccache", "sccache", "distcc", "icecc", "zapcc"]
        .iter()
        .any(|wrapper| lower == *wrapper || lower.contains(wrapper))
}

fn has_native_executable_magic_bytes(magic: &[u8]) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(
            magic,
            [0xFE, 0xED, 0xFA, 0xCE | 0xCF]
                | [0xCE | 0xCF, 0xFA, 0xED, 0xFE]
                | [0xCA, 0xFE, 0xBA, 0xBE | 0xBF]
                | [0xBE | 0xBF, 0xBA, 0xFE, 0xCA]
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        magic == [0x7F, b'E', b'L', b'F']
    }
    #[cfg(not(unix))]
    {
        magic.len() >= 2 && magic[0] == b'M' && magic[1] == b'Z'
    }
}

#[cfg(unix)]
fn has_verified_native_executable_magic(
    real: &std::path::Path,
    expected_meta: &std::fs::Metadata,
) -> bool {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    let Ok(fd) = openat(
        CWD,
        real,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    let mut file = std::fs::File::from(fd);
    let Ok(fd_meta) = file.metadata() else {
        return false;
    };
    if !fd_meta.is_file()
        || fd_meta.dev() != expected_meta.dev()
        || fd_meta.ino() != expected_meta.ino()
        || fd_meta.uid() != 0
        || (fd_meta.mode() & 0o022) != 0
    {
        return false;
    }
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    has_native_executable_magic_bytes(&magic)
}

#[cfg(unix)]
fn is_trusted_system_compiler_root(path: &std::path::Path) -> bool {
    if [
        "/usr/bin",
        "/usr/lib",
        "/usr/libexec",
        "/bin",
        "/Library/Developer",
    ]
    .iter()
    .any(|root| path.starts_with(root))
    {
        return true;
    }
    let mut comps = path.components();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (
            Some(std::path::Component::RootDir),
            Some(std::path::Component::Normal(apps)),
            Some(std::path::Component::Normal(bundle)),
        ) if apps == std::ffi::OsStr::new("Applications")
            && bundle.to_str().is_some_and(|name| {
                name.starts_with("Xcode")
                    && std::path::Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            })
    )
}

#[cfg(unix)]
fn is_verified_system_cgo_tool(candidate: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(dir) = candidate.parent() else {
        return false;
    };
    if !dir.is_absolute() || !is_trusted_system_compiler_root(dir) {
        return false;
    }
    let Ok(dir_link_meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if dir_link_meta.uid() != 0
        || (!dir_link_meta.file_type().is_symlink() && (dir_link_meta.mode() & 0o022) != 0)
    {
        return false;
    }
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    let Ok(canon_dir_meta) = std::fs::metadata(&canon_dir) else {
        return false;
    };
    if canon_dir_meta.uid() != 0
        || (canon_dir_meta.mode() & 0o022) != 0
        || !is_trusted_system_compiler_root(&canon_dir)
    {
        return false;
    }
    let Ok(cand_link_meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if cand_link_meta.uid() != 0 {
        return false;
    }
    let Ok(real) = std::fs::canonicalize(candidate) else {
        return false;
    };
    if has_known_compiler_wrapper_name(candidate)
        || has_known_compiler_wrapper_name(&real)
        || !is_trusted_system_compiler_root(&real)
    {
        return false;
    }
    let Ok(real_meta) = std::fs::symlink_metadata(&real) else {
        return false;
    };
    if !real_meta.file_type().is_file() || real_meta.uid() != 0 || (real_meta.mode() & 0o022) != 0 {
        return false;
    }
    has_verified_native_executable_magic(&real, &real_meta)
}

#[cfg(unix)]
fn compiler_resolved_subtools_decline_cache(
    verified_cc: &std::path::Path,
    path_env: &std::ffi::OsStr,
) -> bool {
    use std::os::unix::ffi::OsStringExt;
    for prog in ["as", "ld", "cc1", "collect2"] {
        let mut cmd = Command::new(verified_cc);
        cmd.arg(format!("-print-prog-name={prog}"))
            .env("PATH", path_env);
        let Ok(output) = run_command_with_fifo_guard(cmd) else {
            return true;
        };
        if !output.status.success() {
            return true;
        }
        let mut raw = output.stdout;
        if raw.last() != Some(&b'\n') {
            return true;
        }
        raw.pop();
        let resolved_os = std::ffi::OsString::from_vec(raw);
        if resolved_os == std::ffi::OsStr::new(prog) {
            match find_executable_on_path(prog, path_env) {
                PathLookup::Found(found) if !is_verified_system_cgo_tool(&found) => return true,
                PathLookup::AmbiguousEntryPrecedes => return true,
                PathLookup::Found(_) | PathLookup::Missing => {}
            }
        } else {
            // Pass the compiler's returned path verbatim (not lexically cleaned) because the
            // compiler executes it physically via `execve`, so a `symlink/..` cannot collapse
            // into a trusted system root.
            let resolved_path = std::path::Path::new(&resolved_os);
            if !is_verified_system_cgo_tool(resolved_path) {
                return true;
            }
        }
    }
    false
}

/// Whether default cgo compiler tools and compiler-selected sub-tools (`as`, `ld`, `cc1`,
/// `collect2`, target-prefixed assemblers/linkers, `nm`, `strip`, `ar`) resolved on `PATH` cannot
/// be verified as genuine system binaries (for example a wrapper prepended to `PATH`, a relative,
/// empty, or `..`-bearing `PATH` entry preceding the tool, or non-Unix platforms such as Windows
/// where C compiler installation provenance cannot be established without OS ACL checks).
#[cfg(unix)]
fn cgo_tools_on_path_decline_cache(target_os: &str, path_env: Option<&std::ffi::OsStr>) -> bool {
    let Some(path_env) = path_env else {
        return true;
    };
    let cc = go_default_cc(target_os);
    let verified_cc = match find_executable_on_path(cc, path_env) {
        PathLookup::Found(found) if is_verified_system_cgo_tool(&found) => found,
        PathLookup::Found(_) | PathLookup::AmbiguousEntryPrecedes | PathLookup::Missing => {
            return true;
        }
    };
    if compiler_resolved_subtools_decline_cache(&verified_cc, path_env) {
        return true;
    }
    for tool in [
        go_default_cxx(target_os),
        "gccgo",
        "as",
        "ld",
        "real-ld",
        "collect-ld",
        "ld.bfd",
        "ld.gold",
        "ld.lld",
        "nm",
        "gnm",
        "strip",
        "gstrip",
        "ar",
    ] {
        match find_executable_on_path(tool, path_env) {
            PathLookup::Found(found) if !is_verified_system_cgo_tool(&found) => return true,
            PathLookup::AmbiguousEntryPrecedes => return true,
            PathLookup::Found(_) | PathLookup::Missing => {}
        }
    }
    false
}

#[cfg(not(unix))]
const fn cgo_tools_on_path_decline_cache(
    _target_os: &str,
    _path_env: Option<&std::ffi::OsStr>,
) -> bool {
    // Non-Unix targets (including Windows) have no fixed root-owned system C compiler directory
    // verifiable through Rust's standard library, so fail closed whenever cgo is enabled.
    true
}

/// Discover the effective `GOENV` path for `target_dir` before snapshotting and pinning it.
///
/// Uses `go env GOENV` (raw stdout bytes) rather than `go env -json GOENV` because Go's JSON
/// encoder replaces invalid UTF-8 filename bytes with U+FFFD on Unix, which would misclassify an
/// existing non-UTF-8 `GOENV` file as absent (`Off`). Returns `Ok(None)` if the path cannot be
/// represented faithfully on the host platform so callers decline caching while retaining the
/// effective environment.
fn probe_goenv_path(
    go_bin: &str,
    target_dir: &str,
) -> Result<Option<std::ffi::OsString>, CoreError> {
    let mut cmd = Command::new(go_bin);
    cmd.args([
        "env",
        "-json=false",
        "-changed=false",
        "-u=false",
        "-w=false",
        "GOENV",
    ])
    .current_dir(target_dir);
    apply_resolved_tmpdir(&mut cmd);
    apply_test_go_env_isolation(&mut cmd);
    let output = run_command_with_fifo_guard(cmd)?;
    if !output.status.success() {
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    let mut raw = output.stdout;
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if cfg!(windows) && raw.last() == Some(&b'\r') {
            raw.pop();
        }
    } else {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(Some(std::ffi::OsString::from_vec(raw)))
    }
    #[cfg(not(unix))]
    {
        Ok(String::from_utf8(raw)
            .ok()
            .filter(|s| !s.contains('\u{FFFD}'))
            .map(std::ffi::OsString::from))
    }
}

/// Probe all non-costly Go toolchain, build, and cgo settings in one `go env -json` invocation
/// under an optional immutable `TempGoEnvPin`. Safe even when `CGO_ENABLED=0` and `CGO_CFLAGS` has
/// malformed quoting because Go's `ExtraEnvVarsCostly` are excluded.
fn probe_noncostly_toolchain(
    go_bin: &str,
    target_dir: &str,
    pin: Option<&TempGoEnvPin>,
) -> Result<GoToolchain, CoreError> {
    let mut cmd = Command::new(go_bin);
    cmd.args(["env", "-json", "-changed=false", "-u=false", "-w=false"])
        .args(GO_ENV_SETTINGS)
        .args(GO_HELPER_DOWNLOAD_ENV_SETTINGS)
        .args(GO_CGO_NONCOSTLY_GUARD_SETTINGS)
        .arg("GOROOT")
        .arg("GOWORK")
        .arg("GOMOD")
        .arg("GOENV")
        .current_dir(target_dir);
    apply_resolved_tmpdir(&mut cmd);
    apply_test_go_env_isolation(&mut cmd);
    if let Some(pin) = pin {
        pin.apply(&mut cmd);
    }
    go_toolchain_with_command(cmd)
}

/// Probe Go's `ExtraEnvVarsCostly` cgo flags under the same immutable `TempGoEnvPin` used for the
/// non-costly probe. Returns `true` (decline caching) if any flag is non-default or if `go env`
/// fails (for example malformed quoting in `CGO_CFLAGS` while `CGO_ENABLED != 0`).
fn probe_costly_cgo_flags_decline_cache(
    go_bin: &str,
    target_dir: &str,
    pin: Option<&TempGoEnvPin>,
) -> bool {
    let mut cmd = Command::new(go_bin);
    cmd.args(["env", "-json", "-changed=false", "-u=false", "-w=false"])
        .args(GO_CGO_COSTLY_GUARD_SETTINGS)
        .current_dir(target_dir);
    apply_resolved_tmpdir(&mut cmd);
    apply_test_go_env_isolation(&mut cmd);
    if let Some(pin) = pin {
        pin.apply(&mut cmd);
    }
    let Ok(output) = run_command_with_fifo_guard(cmd) else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice(&output.stdout) else {
        return true;
    };
    cgo_costly_flags_decline_source_cache(&map)
}

// Targets without native TLS (such as `x86_64-pc-windows-gnu`) expand `thread_local!` through
// the non-const OS-key arm, triggering Clippy's `missing_const_for_thread_local` despite explicit
// `const { ... }` initializers.
#[cfg(test)]
std::thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static TEST_ISOLATE_CGO_ENV_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[allow(clippy::missing_const_for_thread_local)]
    static TEST_GO_ENV_OVERRIDES: std::cell::RefCell<Vec<(String, std::ffi::OsString)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) struct TestGoEnvIsolationGuard;

#[cfg(test)]
impl Drop for TestGoEnvIsolationGuard {
    fn drop(&mut self) {
        TEST_ISOLATE_CGO_ENV_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

#[cfg(test)]
pub(crate) struct TestGoEnvOverrideGuard {
    previous: Vec<(String, std::ffi::OsString)>,
}

#[cfg(test)]
impl Drop for TestGoEnvOverrideGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.previous);
        TEST_GO_ENV_OVERRIDES.with(|cell| *cell.borrow_mut() = prev);
    }
}

/// Isolate child `go env` / `goextract` subprocesses spawned on the current test thread from
/// ambient cgo / C-compiler / `GOENV` settings without mutating process-wide environment state.
#[cfg(test)]
pub(crate) fn test_isolate_ambient_cgo_env() -> TestGoEnvIsolationGuard {
    TEST_ISOLATE_CGO_ENV_DEPTH.with(|depth| depth.set(depth.get() + 1));
    TestGoEnvIsolationGuard
}

/// Override environment variables passed to child `go env` / `goextract` subprocesses on the
/// current test thread (including `PATH` inspected by `cgo_tools_on_path_decline_cache`) without
/// mutating process-wide environment state.
#[cfg(test)]
pub(crate) fn test_override_go_env(
    vars: Vec<(String, std::ffi::OsString)>,
) -> TestGoEnvOverrideGuard {
    let previous =
        TEST_GO_ENV_OVERRIDES.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), vars));
    TestGoEnvOverrideGuard { previous }
}

#[cfg(all(test, unix))]
pub(crate) fn test_default_cc_for_host() -> Option<(&'static str, PathBuf)> {
    let target_os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else {
        "linux"
    };
    let cc = go_default_cc(target_os);
    test_find_executable_on_path(cc).map(|found| (cc, found))
}

#[cfg(all(test, unix))]
pub(crate) fn test_find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    match find_executable_on_path(name, &path_env) {
        PathLookup::Found(found) => Some(found),
        PathLookup::Missing | PathLookup::AmbiguousEntryPrecedes => None,
    }
}

#[cfg(test)]
pub(crate) fn test_go_env_override(key: &str) -> Option<std::ffi::OsString> {
    TEST_GO_ENV_OVERRIDES.with(|cell| {
        cell.borrow()
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    })
}

#[cfg(not(test))]
pub(crate) fn test_go_env_override(_key: &str) -> Option<std::ffi::OsString> {
    None
}

#[cfg(test)]
fn test_go_env_isolation_active() -> bool {
    TEST_ISOLATE_CGO_ENV_DEPTH.with(|depth| depth.get() > 0)
}

#[cfg(not(test))]
const fn test_go_env_isolation_active() -> bool {
    false
}

#[cfg(test)]
fn apply_test_go_env_isolation(cmd: &mut Command) {
    if test_go_env_isolation_active() {
        cmd.env("GOENV", "off");
        cmd.env_remove("CGO_ENABLED");
        for var in GO_CGO_NONCOSTLY_GUARD_SETTINGS {
            cmd.env_remove(var);
        }
        for var in GO_CGO_COSTLY_GUARD_SETTINGS {
            cmd.env_remove(var);
        }
        for var in C_COMPILER_INCLUDE_ENV_VARS {
            cmd.env_remove(var);
        }
    }
    TEST_GO_ENV_OVERRIDES.with(|cell| {
        for (k, v) in cell.borrow().iter() {
            cmd.env(k, v);
        }
    });
}

#[cfg(not(test))]
fn apply_test_go_env_isolation(_cmd: &mut Command) {}

fn ambient_c_compiler_env_declines_cache(cgo_enabled: &str) -> bool {
    if cgo_enabled == "0" {
        return false;
    }
    C_COMPILER_INCLUDE_ENV_VARS.iter().any(|var| {
        if let Some(overridden) = test_go_env_override(var) {
            !overridden.is_empty()
        } else if test_go_env_isolation_active() {
            false
        } else {
            std::env::var_os(var).is_some_and(|v| !v.is_empty())
        }
    })
}

/// Normalize relative ambient temporary directory env vars (`TMPDIR`, `GOTMPDIR`, plus Windows
/// `TMP`/`TEMP`) to absolute paths before changing a child subprocess's working directory so Go
/// tools never fail with `stat <rel>: no such file or directory`.
fn apply_resolved_tmpdir(cmd: &mut Command) {
    #[cfg(unix)]
    const TEMP_VARS: &[&str] = &["TMPDIR", "GOTMPDIR"];
    #[cfg(windows)]
    const TEMP_VARS: &[&str] = &["TMP", "TEMP", "TMPDIR", "GOTMPDIR"];

    for &var in TEMP_VARS {
        let Some(raw) = std::env::var_os(var) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let path = std::path::Path::new(&raw);
        if path.is_relative() {
            if let Ok(resolved) = resolve_temp_dir(path) {
                cmd.env(var, resolved);
            }
        }
    }
}

/// The `GOTOOLCHAIN` policy an UNSET `GOTOOLCHAIN` means: Go's own documented default. An unset
/// setting reads as an empty value, and the empty string is not a policy `go build` accepts, so the
/// effective policy is what the build pin has to preserve.
const GO_TOOLCHAIN_DEFAULT: &str = "auto";

/// Build a credential-safe diagnostic summary of `go env -json` stdout.
///
/// Never includes raw values (which may contain `GOPROXY` credentials or `GOAUTH` tokens): emits
/// only sorted key names when valid JSON, or a redacted byte count otherwise.
fn redact_go_env_stdout(stdout: &str) -> String {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(stdout) {
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort_unstable();
        return format!("keys=[{}] ({} bytes)", keys.join(", "), stdout.len());
    }
    format!("<redacted non-JSON output; {} bytes>", stdout.len())
}

/// Parse `go env -json NAME...` output into a JSON object map.
fn parse_go_env_map(
    stdout: &str,
    settings: &[&str],
) -> Result<serde_json::Map<String, serde_json::Value>, CoreError> {
    let parsed: serde_json::Value =
        serde_json::from_str(stdout).map_err(|_| CoreError::GoEnvUnreadable {
            requested: settings.join(" "),
            expected: settings.len(),
            found: 0,
            stdout: redact_go_env_stdout(stdout),
        })?;
    let serde_json::Value::Object(map) = parsed else {
        return Err(CoreError::GoEnvUnreadable {
            requested: settings.join(" "),
            expected: settings.len(),
            found: 0,
            stdout: redact_go_env_stdout(stdout),
        });
    };
    Ok(map)
}

/// Extract `(NAME, exact_value)` pairs in `settings` order from a parsed `go env -json` map.
fn extract_go_env_settings<'a>(
    map: &serde_json::Map<String, serde_json::Value>,
    stdout: &str,
    settings: &'a [&'a str],
) -> Result<Vec<(&'a str, String)>, CoreError> {
    let mut out = Vec::with_capacity(settings.len());
    for setting in settings {
        if let Some(value) = map.get(*setting).and_then(serde_json::Value::as_str) {
            out.push((*setting, value.to_string()));
        }
    }
    if out.len() != settings.len() {
        return Err(CoreError::GoEnvUnreadable {
            requested: settings.join(" "),
            expected: settings.len(),
            found: out.len(),
            stdout: redact_go_env_stdout(stdout),
        });
    }
    Ok(out)
}

/// Parse `go env -json NAME...` output into `(NAME, exact_value)` pairs in `settings` order.
///
/// Preserves exact string values without trimming whitespace or splitting lines, so trailing
/// Unicode whitespace (such as U+00A0) and embedded newlines in `GOFLAGS` remain intact. Any
/// malformed JSON or missing/non-string requested setting is [`CoreError::GoEnvUnreadable`].
///
/// Pure, so every reading a real toolchain can produce is testable without one.
#[cfg(test)]
fn go_env_reading<'a>(
    stdout: &str,
    settings: &'a [&'a str],
) -> Result<Vec<(&'a str, String)>, CoreError> {
    let map = parse_go_env_map(stdout, settings)?;
    extract_go_env_settings(&map, stdout, settings)
}

/// Go's exact `cmd/internal/quoted.isSpaceByte`: only the 4 ASCII whitespace bytes separate fields.
const fn is_go_space_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Parse `GOFLAGS` using Go's exact `cmd/internal/quoted.Split` rules:
/// - Only ASCII `' '`, `'\t'`, `'\n'`, `'\r'` separate fields.
/// - Single (`'`) or double (`"`) quotes are recognized ONLY at the start of a field (with NO
///   backslash escape processing); quotes further inside an unquoted field are literal bytes.
/// - An unterminated quoted field returns `None`.
fn split_go_quoted(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        while pos < bytes.len() && is_go_space_byte(bytes[pos]) {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'"' || bytes[pos] == b'\'' {
            let quote = bytes[pos];
            pos += 1;
            let start = pos;
            while pos < bytes.len() && bytes[pos] != quote {
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            out.push(text[start..pos].to_string());
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < bytes.len() && !is_go_space_byte(bytes[pos]) {
            pos += 1;
        }
        out.push(text[start..pos].to_string());
    }
    Some(out)
}

/// Encode tokens canonically with Go's exact `cmd/internal/quoted.Join` semantics.
fn join_go_quoted(tokens: &[String]) -> Option<String> {
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let saw_space = token.bytes().any(is_go_space_byte);
        let saw_single = token.contains('\'');
        let saw_double = token.contains('"');
        if !token.is_empty() && !saw_space && !saw_single && !saw_double {
            out.push_str(token);
        } else if !saw_single {
            out.push('\'');
            out.push_str(token);
            out.push('\'');
        } else if !saw_double {
            out.push('"');
            out.push_str(token);
            out.push('"');
        } else {
            return None;
        }
    }
    Some(out)
}

/// Whether `token` satisfies Go's `cmd/go/internal/base/goflags.go` basic flag syntax (`-x`, `--x`,
/// `-x=v`, `--x=v`).
fn is_valid_goflags_token(token: &str) -> bool {
    token.starts_with('-')
        && token != "-"
        && token != "--"
        && !token.starts_with("---")
        && !token.starts_with("-=")
        && !token.starts_with("--=")
}

/// Whether `token` is any `-p` / `--p` flag or assignment (valid or invalid).
fn is_any_go_parallelism_flag(token: &str) -> bool {
    token == "-p" || token == "--p" || token.starts_with("-p=") || token.starts_with("--p=")
}

/// Whether `token` is an unambiguously valid positive decimal integer parallelism flag (`-p=N` or
/// `--p=N`, `^[1-9][0-9]*$` fitting in positive `i32`).
///
/// Go parses `-p` with `strconv.ParseInt(s, 0, strconv.IntSize)` and rejects `<= 0` and invalid
/// octal/base-0 spellings like `08` or `"4"`. Restricting stripping to leading-nonzero decimal
/// positive `i32` guarantees every stripped token is accepted identically on both 32-bit and 64-bit
/// Go toolchains, while preserving malformed or semantic flags verbatim.
fn is_validated_go_parallelism_flag(token: &str) -> bool {
    let Some(value) = token
        .strip_prefix("-p=")
        .or_else(|| token.strip_prefix("--p="))
    else {
        return false;
    };
    let Some(&first) = value.as_bytes().first() else {
        return false;
    };
    (b'1'..=b'9').contains(&first)
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<i32>().is_ok_and(|n| n > 0)
}

/// Normalize `GOFLAGS` for cache identity only, stripping validated `-p=N`/`--p=N` tokens while
/// preserving token order and all semantic flags. Malformed quoting, non-flag tokens, Unicode
/// whitespace, any unvalidated `-p`/`--p` assignment (such as `-p=0 -p=4` vs `-p=4 -p=0`), or
/// unrepresentable quoting is returned verbatim so cache keys never alias distinct or invalid
/// inputs.
fn normalize_goflags_for_identity(raw: &str) -> String {
    if raw
        .chars()
        .any(|ch| ch.is_whitespace() && !(ch.is_ascii() && is_go_space_byte(ch as u8)))
    {
        return raw.to_string();
    }
    let trimmed = raw.trim_matches(|ch: char| ch.is_ascii() && is_go_space_byte(ch as u8));
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(tokens) = split_go_quoted(trimmed) else {
        return raw.to_string();
    };
    if tokens.iter().any(|token| !is_valid_goflags_token(token)) {
        return raw.to_string();
    }
    if tokens
        .iter()
        .any(|token| is_any_go_parallelism_flag(token) && !is_validated_go_parallelism_flag(token))
    {
        return raw.to_string();
    }
    let kept: Vec<String> = tokens
        .into_iter()
        .filter(|token| !is_validated_go_parallelism_flag(token))
        .collect();
    join_go_quoted(&kept).unwrap_or_else(|| raw.to_string())
}

/// Whether a `GOFLAGS` value configures external input/remapping flags (`-overlay`, `-modfile`,
/// `-toolexec`, `-C`) or malformed quoting that makes the module's input surface unprovable.
fn goflags_declines_source_cache(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|ch: char| ch.is_ascii() && is_go_space_byte(ch as u8));
    if trimmed.is_empty() {
        return false;
    }
    let Some(tokens) = split_go_quoted(trimmed) else {
        return true;
    };
    tokens.iter().any(|token| {
        let stripped = token
            .strip_prefix("--")
            .or_else(|| token.strip_prefix('-'))
            .unwrap_or("");
        let name = stripped.split_once('=').map_or(stripped, |(k, _)| k);
        matches!(name, "overlay" | "modfile" | "toolexec" | "C")
    })
}

/// The [`GoToolchain`] a [`GO_ENV_SETTINGS`] `go env -json` reading describes.
///
/// Pure so the real-world readings — including an unset `GOTOOLCHAIN` — are testable on a machine
/// with no `go` at all.
#[allow(clippy::too_many_lines)]
fn go_toolchain_from_env(stdout: &str) -> Result<GoToolchain, CoreError> {
    let env_map = parse_go_env_map(stdout, &GO_ENV_SETTINGS)?;
    let reading = extract_go_env_settings(&env_map, stdout, &GO_ENV_SETTINGS)?;
    let value = |name: &str| -> &str {
        reading
            .iter()
            .find(|(setting, _)| *setting == name)
            .map_or("", |(_, value)| value.as_str())
    };
    let version = value("GOVERSION").to_string();
    let selection = match value("GOTOOLCHAIN") {
        "" => GO_TOOLCHAIN_DEFAULT.to_string(),
        set => set.to_string(),
    };
    let host_os = value("GOHOSTOS").to_string();
    let host_arch = value("GOHOSTARCH").to_string();
    let target_os = value("GOOS").to_string();
    let identity = reading
        .iter()
        .filter(|(setting, _)| !matches!(*setting, "GOHOSTOS" | "GOHOSTARCH"))
        .map(|(setting, value)| {
            if *setting == "GOFLAGS" {
                let normalized = normalize_goflags_for_identity(value);
                format!("{setting}={normalized:?}")
            } else {
                format!("{setting}={value:?}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let helper_identity = reading
        .iter()
        .filter(|(setting, _)| {
            matches!(
                *setting,
                "GOVERSION" | "GOHOSTOS" | "GOHOSTARCH" | "GOTOOLCHAIN"
            )
        })
        .map(|(setting, value)| format!("{setting}={value:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    let helper_download_env = GO_HELPER_DOWNLOAD_ENV_SETTINGS
        .iter()
        .filter_map(|&setting| {
            let val = env_map.get(setting)?.as_str()?;
            (!val.is_empty()).then(|| (setting, val.to_string()))
        })
        .collect::<Vec<_>>();
    let goroot = env_map
        .get("GOROOT")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let gomodcache = env_map
        .get("GOMODCACHE")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let gowork = env_map
        .get("GOWORK")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let gomod = env_map
        .get("GOMOD")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let goenv = std::ffi::OsString::from(
        env_map
            .get("GOENV")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
    );
    let has_lossy_utf8 = env_map.iter().any(|(key, val)| {
        key != "GOENV" && val.as_str().is_some_and(|text| text.contains('\u{FFFD}'))
    });
    let target_arch = value("GOARCH").to_string();
    let cgo_enabled = value("CGO_ENABLED").to_string();
    let raw_goflags = value("GOFLAGS").to_string();
    let has_uncacheable_goflags = goflags_declines_source_cache(&raw_goflags) || has_lossy_utf8;
    let has_uncacheable_cgo_env =
        cgo_env_declines_source_cache(value("GOOS"), &cgo_enabled, &env_map);
    Ok(GoToolchain {
        version,
        selection,
        host_os,
        host_arch,
        target_os,
        target_arch,
        cgo_enabled,
        raw_goflags,
        identity,
        helper_identity,
        helper_download_env,
        goroot,
        gomodcache,
        gowork,
        gomod,
        has_uncacheable_goflags,
        has_uncacheable_cgo_env,
        goenv,
        goenv_snapshot: GoEnvSnapshot::Off,
        go_binary_digest: String::new(),
    })
}

fn go_toolchain_with_command(cmd: Command) -> Result<GoToolchain, CoreError> {
    let output = run_command_with_fifo_guard(cmd)?;
    if !output.status.success() {
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    go_toolchain_from_env(&String::from_utf8_lossy(&output.stdout))
}

/// Hash the remainder of an already-opened verified native executable descriptor after its magic
/// prefix was checked, returning the full BLAKE3 hex digest.
fn hash_verified_executable_stream(
    file: &mut std::fs::File,
    magic_prefix: &[u8],
) -> Option<String> {
    use std::io::Read;

    let mut hasher = blake3::Hasher::new();
    hasher.update(magic_prefix);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Verify that `path` resolves to a genuine, executable, non-world-writable native binary and
/// return its BLAKE3 content digest.
fn verified_native_executable_digest(path: &std::path::Path) -> Option<String> {
    let real_path = std::fs::canonicalize(path).ok()?;
    #[cfg(unix)]
    {
        use rustix::fs::{access, openat, Access, Mode, OFlags, CWD};
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        access(&real_path, Access::EXEC_OK).ok()?;
        let expected_meta = std::fs::symlink_metadata(&real_path).ok()?;
        if !expected_meta.file_type().is_file() || (expected_meta.mode() & 0o002) != 0 {
            return None;
        }
        let fd = openat(
            CWD,
            &real_path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let mut file = std::fs::File::from(fd);
        let fd_meta = file.metadata().ok()?;
        if !fd_meta.is_file()
            || fd_meta.dev() != expected_meta.dev()
            || fd_meta.ino() != expected_meta.ino()
            || (fd_meta.mode() & 0o002) != 0
        {
            return None;
        }
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).ok()?;
        if !has_native_executable_magic_bytes(&magic) {
            return None;
        }
        hash_verified_executable_stream(&mut file, &magic)
    }
    #[cfg(not(unix))]
    {
        use std::io::Read;

        let meta = std::fs::metadata(&real_path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut file = std::fs::File::open(&real_path).ok()?;
        let mut magic = [0u8; 2];
        file.read_exact(&mut magic).ok()?;
        if !has_native_executable_magic_bytes(&magic) {
            return None;
        }
        hash_verified_executable_stream(&mut file, &magic)
    }
}

/// Verify that the resolved `go` executable is a genuine native binary matching `GOROOT/bin/go`
/// (not a wrapper script, a broken-shebang file that `execve` skips with `ENOENT`, or a different
/// executable from the toolchain reported by `go env`) and return its BLAKE3 content digest.
fn verified_go_toolchain_binary_digest(
    candidate: &std::path::Path,
    goroot: &str,
) -> Option<String> {
    if goroot.is_empty() {
        return None;
    }
    let go_exe = if cfg!(windows) { "go.exe" } else { "go" };
    let expected_go = std::path::Path::new(goroot).join("bin").join(go_exe);
    let real_found = std::fs::canonicalize(candidate).ok()?;
    let real_expected = std::fs::canonicalize(&expected_go).ok()?;
    if real_found != real_expected {
        return None;
    }
    verified_native_executable_digest(&real_found)
}

/// Verify that the effective Go toolchain's required compiler tools under
/// `GOROOT/pkg/tool/<GOHOSTOS>_<GOHOSTARCH>/` (`compile`, `asm`, plus `cgo` when cgo is enabled)
/// exist as executable native binaries and return their combined BLAKE3 content digest.
fn verified_go_tool_binaries_digest(
    goroot: &str,
    host_os: &str,
    host_arch: &str,
    need_cgo_tool: bool,
) -> Option<String> {
    if goroot.is_empty() || host_os.is_empty() || host_arch.is_empty() {
        return None;
    }
    let tool_dir = std::path::Path::new(goroot)
        .join("pkg")
        .join("tool")
        .join(format!("{host_os}_{host_arch}"));
    let ext = if host_os == "windows" { ".exe" } else { "" };
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-go-tools-v1\0");
    let tools: &[&str] = if need_cgo_tool {
        &["compile", "asm", "cgo"]
    } else {
        &["compile", "asm"]
    };
    for tool in tools {
        let tool_path = tool_dir.join(format!("{tool}{ext}"));
        let digest = verified_native_executable_digest(&tool_path)?;
        hasher.update(tool.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Resolve `go_bin` unambiguously to the native `GOROOT/bin/go` binary reported by `go env` and
/// return its BLAKE3 content digest, or `None` if a wrapper script, broken-shebang file, or
/// relative/empty/`..`/special `PATH` entry prevents verification.
fn verified_go_executable_digest(
    go_bin: &str,
    path_env: Option<&std::ffi::OsStr>,
    goroot: &str,
) -> Option<String> {
    let bin_path = std::path::Path::new(go_bin);
    if bin_path.components().count() != 1
        || !matches!(
            bin_path.components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return bin_path
            .is_absolute()
            .then(|| verified_go_toolchain_binary_digest(bin_path, goroot))
            .flatten();
    }
    let path_env = path_env?;
    if path_env.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        match find_executable_on_path(go_bin, path_env) {
            PathLookup::Found(found) => verified_go_toolchain_binary_digest(&found, goroot),
            PathLookup::AmbiguousEntryPrecedes | PathLookup::Missing => None,
        }
    }
    #[cfg(not(unix))]
    {
        use std::path::Component;
        let pathext = std::env::var_os("PATHEXT")
            .unwrap_or_else(|| std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD"));
        let exts: Vec<String> = pathext
            .to_string_lossy()
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| {
                if e.starts_with('.') {
                    e.to_string()
                } else {
                    format!(".{e}")
                }
            })
            .collect();
        let has_ext = go_bin.contains('.');
        for dir in std::env::split_paths(path_env) {
            if dir.as_os_str().is_empty()
                || !dir.is_absolute()
                || dir.components().any(|c| matches!(c, Component::ParentDir))
            {
                return None;
            }
            if has_ext {
                let candidate = dir.join(go_bin);
                if let Ok(meta) = std::fs::metadata(&candidate) {
                    if !meta.is_dir() {
                        return meta
                            .is_file()
                            .then(|| verified_go_toolchain_binary_digest(&candidate, goroot))
                            .flatten();
                    }
                }
            }
            for ext in &exts {
                let candidate = dir.join(format!("{go_bin}{ext}"));
                if let Ok(meta) = std::fs::metadata(&candidate) {
                    if !meta.is_dir() {
                        return meta
                            .is_file()
                            .then(|| verified_go_toolchain_binary_digest(&candidate, goroot))
                            .flatten();
                    }
                }
            }
        }
        None
    }
}

fn dir_exists_and_writable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.is_dir()
            && rustix::fs::access(
                path,
                rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
            )
            .is_ok()
    }
    #[cfg(not(unix))]
    {
        meta.is_dir()
    }
}

fn dir_or_nearest_ancestor_is_dir(path: &std::path::Path, require_writable: bool) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut cur = path;
    loop {
        match std::fs::metadata(cur) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return false;
                }
                if !require_writable {
                    return true;
                }
                #[cfg(unix)]
                {
                    return rustix::fs::access(
                        cur,
                        rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
                    )
                    .is_ok();
                }
                #[cfg(not(unix))]
                {
                    return true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Reject dangling symlinks: `os.MkdirAll` fails when the target or an ancestor is
                // a broken symlink even though its parent directory is writable.
                if std::fs::symlink_metadata(cur).is_ok() {
                    return false;
                }
                let Some(parent) = cur.parent() else {
                    return false;
                };
                cur = parent;
            }
            Err(_) => return false,
        }
    }
}

/// Validate `GOCACHE` against Go's `cmd/go/internal/cache.Open` layout requirements:
/// - must be absolute and not a dangling symlink or regular file;
/// - if absent, its nearest existing ancestor must be a writable directory;
/// - if present, it must be a writable directory and none of the 256 hex shard entries (`00`..`ff`)
///   may be obstructed by a non-directory, read-only directory, or dangling symlink.
fn gocache_layout_valid(gocache: &std::path::Path) -> bool {
    if !gocache.is_absolute()
        || gocache
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    match std::fs::metadata(gocache) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return dir_or_nearest_ancestor_is_dir(gocache, true);
        }
        Err(_) => return false,
        Ok(_) => {
            if !dir_exists_and_writable(gocache) {
                return false;
            }
        }
    }
    for shard_idx in 0u8..=255 {
        let shard = gocache.join(format!("{shard_idx:02x}"));
        match std::fs::metadata(&shard) {
            Ok(_) => {
                if !dir_exists_and_writable(&shard) {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&shard).is_ok() {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

fn effective_os_tmpdir_for_go() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(raw) = effective_env_os("TMPDIR").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(raw);
            if p.is_relative() {
                if let Ok(resolved) = resolve_temp_dir(&p) {
                    return resolved;
                }
            }
            return p;
        }
        PathBuf::from("/tmp")
    }
    #[cfg(not(unix))]
    {
        for var in ["TMP", "TEMP", "USERPROFILE"] {
            if let Some(raw) = effective_env_os(var).filter(|v| !v.is_empty()) {
                let p = PathBuf::from(raw);
                if p.is_relative() {
                    if let Ok(resolved) = resolve_temp_dir(&p) {
                        return resolved;
                    }
                }
                return p;
            }
        }
        std::env::temp_dir()
    }
}

/// Whether effective Go build-cache or temporary-directory settings (`GOCACHE=off`, relative or
/// obstructed `GOCACHE`, dangling symlink `GOCACHE`, external `GOCACHEPROG`, nonexistent/unwritable
/// `GOTMPDIR` or `TMPDIR`, or invalid `GOMODCACHE` / regular-file ancestor) would prevent fresh
/// extraction from succeeding.
fn go_cache_and_temp_env_declines_cache(tc: &GoToolchain) -> bool {
    let setting = |name: &str| -> Option<&str> {
        tc.helper_download_env
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    };
    if setting("GOCACHEPROG").is_some() {
        return true;
    }
    let Some(gocache) = setting("GOCACHE") else {
        return true;
    };
    if gocache == "off" || !gocache_layout_valid(std::path::Path::new(gocache)) {
        return true;
    }
    if let Some(gotmpdir) = setting("GOTMPDIR") {
        let gotmp_path = std::path::Path::new(gotmpdir);
        if !gotmp_path.is_absolute()
            || gotmp_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || !dir_exists_and_writable(gotmp_path)
        {
            return true;
        }
    } else {
        let os_tmp = effective_os_tmpdir_for_go();
        if os_tmp
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
            || !dir_exists_and_writable(&os_tmp)
        {
            return true;
        }
    }
    !tc.gomodcache.is_empty()
        && (std::path::Path::new(&tc.gomodcache)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
            || !dir_or_nearest_ancestor_is_dir(std::path::Path::new(&tc.gomodcache), false))
}

fn probe_path_and_ambient_cgo_env_decline(tc: &GoToolchain) -> bool {
    let cgo_disabled = tc.identity.lines().any(|line| line == "CGO_ENABLED=\"0\"");
    if cgo_disabled || tc.has_uncacheable_cgo_env {
        return false;
    }
    let path_declines = if let Some(overridden_path) = test_go_env_override("PATH") {
        cgo_tools_on_path_decline_cache(&tc.target_os, Some(overridden_path.as_os_str()))
    } else if test_go_env_isolation_active() {
        false
    } else {
        cgo_tools_on_path_decline_cache(&tc.target_os, std::env::var_os("PATH").as_deref())
    };
    ambient_c_compiler_env_declines_cache("1") || path_declines
}

fn go_toolchain_with_pin(
    go_bin: &str,
    target_dir: &str,
    pin: Option<&TempGoEnvPin>,
) -> Result<GoToolchain, CoreError> {
    // 1. When no pin was supplied, discover the effective GOENV path first and immediately
    //    snapshot + pin it BEFORE reading any toolchain/build/cgo setting so every probe (both
    //    when CGO_ENABLED=0 and CGO_ENABLED=1) and any subsequent `goextract` run observe one
    //    immutable GOENV snapshot.
    let owned_pin_state = if pin.is_none() {
        if let Some(real_goenv) = probe_goenv_path(go_bin, target_dir)? {
            let snap = snapshot_goenv_file(&real_goenv, target_dir);
            if matches!(snap, GoEnvSnapshot::SpecialFile) {
                return Err(CoreError::Config {
                    message: format!(
                        "GOENV path '{}' is a non-regular special file (such as a FIFO or device) and cannot be read safely",
                        std::path::Path::new(&real_goenv).display()
                    ),
                });
            }
            let owned_pin = TempGoEnvPin::from_snapshot(&snap);
            Some((real_goenv, snap, owned_pin))
        } else {
            let snap = GoEnvSnapshot::Unbounded;
            let owned_pin = TempGoEnvPin::from_snapshot(&snap);
            Some((std::ffi::OsString::new(), snap, owned_pin))
        }
    } else {
        None
    };

    let unpinnable = owned_pin_state
        .as_ref()
        .is_some_and(|(_, _, owned_pin)| !owned_pin.is_pinned());
    let active_pin = if unpinnable {
        None
    } else {
        pin.or_else(|| owned_pin_state.as_ref().map(|(_, _, p)| p))
    };

    // 2. Probe all non-costly settings under `active_pin`.
    let mut tc = probe_noncostly_toolchain(go_bin, target_dir, active_pin)?;
    if let Some((ref real_goenv, ref snap, _)) = owned_pin_state {
        tc.goenv.clone_from(real_goenv);
        tc.goenv_snapshot = snap.clone();
    }
    if unpinnable {
        // An unreadable/oversized GOENV file cannot be pinned consistently.
        tc.has_uncacheable_cgo_env = true;
        return Ok(tc);
    }

    // 3. Always verify `go` itself resolves unambiguously to the native `GOROOT/bin/go`
    //    executable reported by `go env` and verify the effective compiler tools under
    //    `GOROOT/pkg/tool/<GOHOSTOS>_<GOHOSTARCH>/` (`compile`, `asm`, and `cgo` when enabled),
    //    recording their content digests so wrapper scripts, missing/non-executable compiler
    //    binaries, or `..`-bearing/special `PATH` entries cannot produce stale local or Store hits.
    let cgo_disabled = tc.identity.lines().any(|line| line == "CGO_ENABLED=\"0\"");
    let overridden_path = test_go_env_override("PATH");
    let effective_path = overridden_path
        .as_deref()
        .map(std::ffi::OsStr::to_os_string)
        .or_else(|| std::env::var_os("PATH"));
    let go_digest = verified_go_executable_digest(go_bin, effective_path.as_deref(), &tc.goroot);
    if go_digest.is_none() && (overridden_path.is_some() || !test_go_env_isolation_active()) {
        tc.has_uncacheable_cgo_env = true;
    }
    if let Some(tool_digest) =
        verified_go_tool_binaries_digest(&tc.goroot, &tc.host_os, &tc.host_arch, !cgo_disabled)
    {
        let mut combined = blake3::Hasher::new();
        combined.update(go_digest.as_deref().unwrap_or("").as_bytes());
        combined.update(b"\0");
        combined.update(tool_digest.as_bytes());
        tc.go_binary_digest = combined.finalize().to_hex().to_string();
    } else {
        tc.has_uncacheable_cgo_env = true;
    }

    // 3b. Decline caching when effective `GOCACHE`, `GOCACHEPROG`, `GOTMPDIR`, `TMPDIR`, or
    //     `GOMODCACHE` settings cannot support a real extraction.
    if go_cache_and_temp_env_declines_cache(&tc) {
        tc.has_uncacheable_cgo_env = true;
    }

    // 4. Only when effective CGO_ENABLED != "0" (from the pinned reading), probe costly cgo flags
    //    under the exact same immutable `active_pin` and check ambient compiler env + PATH tools.
    if !cgo_disabled && !tc.has_uncacheable_cgo_env {
        let costly_declines = probe_costly_cgo_flags_decline_cache(go_bin, target_dir, active_pin);
        if costly_declines || probe_path_and_ambient_cgo_env_decline(&tc) {
            tc.has_uncacheable_cgo_env = true;
        }
    }

    // 5. If the user's GOENV file mutated while we were probing, decline caching.
    if let Some((ref real_goenv, ref snap, _)) = owned_pin_state {
        if snapshot_goenv_file(real_goenv, target_dir) != *snap {
            tc.has_uncacheable_cgo_env = true;
        }
    }
    Ok(tc)
}

fn go_toolchain(go_bin: &str, target_dir: &str) -> Result<GoToolchain, CoreError> {
    go_toolchain_with_pin(go_bin, target_dir, None)
}

fn apply_helper_build_env(cmd: &mut Command, toolchain: &GoToolchain) {
    // Isolate the helper build from ambient workspace, module-mode, FIPS, cgo, external-linker,
    // compiler-debug, cross-compilation, and target feature settings: `goextract` is a pure-Go
    // host driver tool (`CGO_ENABLED=0`, `GO111MODULE=on`, `GOFIPS140=off`, `GOOS=GOHOSTOS`,
    // `GOARCH=GOHOSTARCH`, `GOWORK=off`, `GOENV=off`, empty `GOFLAGS`/`GOEXPERIMENT`/
    // `GO_EXTLINK_ENABLED`/compiler-debug/arch-feature vars). Leave `GODEBUG` untouched so user
    // TLS/network knobs remain effective during module downloads. Pin `GOTOOLCHAIN` to the
    // target's selected toolchain and forward download/VCS/cache settings read from the user's
    // effective Go env (including `go env -w`) so corporate proxies, `GOVCS`, and custom module
    // caches keep working under `GOENV=off`.
    cmd.env("GOWORK", "off")
        .env("GOENV", "off")
        .env("GO111MODULE", "on")
        .env("GOFIPS140", "off")
        .env("GOFLAGS", "")
        .env("GOEXPERIMENT", "")
        .env("CGO_ENABLED", "0")
        .env("GO_EXTLINK_ENABLED", "")
        .env("GOCOMPILEDEBUG", "")
        .env("GOSSAFUNC", "")
        .env("GOSSADIR", "")
        .env("GOCLOBBERDEADHASH", "")
        .env(
            "GOTOOLCHAIN",
            goextract_build_toolchain(&toolchain.version, &toolchain.selection),
        );
    for setting in GO_ARCH_FEATURE_SETTINGS {
        cmd.env(setting, "");
    }
    if !toolchain.host_os.is_empty() {
        cmd.env("GOOS", &toolchain.host_os);
    }
    if !toolchain.host_arch.is_empty() {
        cmd.env("GOARCH", &toolchain.host_arch);
    }
    for (setting, value) in &toolchain.helper_download_env {
        if *setting == "GOTMPDIR" {
            let p = std::path::Path::new(value);
            if p.is_relative() {
                if let Ok(resolved) = resolve_temp_dir(p) {
                    cmd.env(setting, resolved);
                    continue;
                }
            }
        }
        cmd.env(setting, value);
    }
    apply_resolved_tmpdir(cmd);
}

/// The `GOTOOLCHAIN` the `goextract` build runs under: the target module's selected version while
/// preserving the caller's switching policy. `auto` may raise that version to `goextract/go.mod`'s
/// floor, `path` may do so only from `PATH`, and `local` or a fixed toolchain remains fixed. A newer
/// `go/types` accepts an older language version, so an allowed raise is safe; silently broadening the
/// caller's download policy is not. Pure so every policy arm is testable without a real toolchain.
fn goextract_build_toolchain(version: &str, selection: &str) -> String {
    if selection == "auto" || selection.ends_with("+auto") {
        format!("{version}+auto")
    } else if selection == "path" || selection.ends_with("+path") {
        format!("{version}+path")
    } else {
        selection.to_string()
    }
}

/// The `(major, minor)` LANGUAGE version a `goX.Y[.Z]` toolchain name declares.
///
/// The language version is what `go/types` gates on — the refusal reads "requires newer Go
/// version go1.27 (application built with go1.26)" — so the patch level, a release candidate
/// suffix, and a development build's commit suffix are all deliberately ignored. A `devel`
/// prefix (what `runtime.Version()` reports for an unreleased toolchain) is stripped first.
///
/// Returns `None` for anything this cannot read as a version, so a name gnr8 does not
/// understand can never be used to CLAIM a skew. Pure, so every arm is testable without a
/// toolchain.
fn language_version(toolchain: &str) -> Option<(u32, u32)> {
    let name = toolchain.trim();
    // `runtime.Version()` on an unreleased toolchain reads "devel go1.28-<commit> <date>".
    let name = name.strip_prefix("devel ").unwrap_or(name);
    let name = name.split_whitespace().next()?;
    let rest = name.strip_prefix("go")?;
    let mut parts = rest.split('.');
    let major = leading_number(parts.next()?)?;
    let minor = leading_number(parts.next()?)?;
    Some((major, minor))
}

/// The leading run of ASCII digits in `text`, as a number.
///
/// `go1.27rc1` and `go1.28-1234abc` both carry a suffix on the minor component; the digits
/// before it are the language version. Returns `None` when there are no leading digits.
fn leading_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Whether the helper cannot type-check the language version the analyzed module selects.
///
/// `true` only when BOTH names read as versions AND the helper's is strictly lower. Anything
/// unreadable on either side answers `false`: gnr8 refuses an extraction it can PROVE is
/// degraded, and never on a guess. A helper NEWER than the module is fine — Go is forward
/// compatible, and a newer `go/types` accepts an older language version.
fn extractor_is_behind_module(module_toolchain: &str, helper_toolchain: &str) -> bool {
    match (
        language_version(module_toolchain),
        language_version(helper_toolchain),
    ) {
        (Some(module), Some(helper)) => helper < module,
        _ => false,
    }
}

/// The cache directory name for one compiled `goextract` binary, over both facts that decide its
/// behavior. Pure so the source/toolchain sensitivity is testable without a real toolchain.
fn goextract_binary_cache_dir_name(source_hash: &str, toolchain: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-goextract-binary-cache-v7\n");
    hasher.update(source_hash.as_bytes());
    hasher.update(b"\ntoolchain\n");
    hasher.update(toolchain.as_bytes());
    hasher.finalize().to_hex().to_string()
}

const HELPER_BINARY_META_VERSION: u32 = 1;
const HELPER_BINARY_META_FILE: &str = "goextract.meta.json";
const HELPER_BINARY_LOCK_FILE: &str = ".build.lock";
const MAX_HELPER_META_BYTES: u64 = 64 * 1024;
const ABANDONED_HELPER_TMP_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct HelperBinaryMeta {
    version: u32,
    cache_key: String,
    binary_len: u64,
    binary_hash: String,
}

/// Content-addressed executable filename inside a helper cache directory.
///
/// Naming the published executable after its own BLAKE3 digest guarantees that a later rebuild
/// producing different bytes never overwrites a previously verified binary while another process
/// holds an [`ExtractorIdentity`] pointing to it.
fn goextract_hashed_binary_name(binary_hash: &str) -> String {
    if cfg!(windows) {
        format!("goextract-{binary_hash}.exe")
    } else {
        format!("goextract-{binary_hash}")
    }
}

/// Resolve a caller-supplied temporary directory path (such as `TMPDIR=/var/tmp/x/a/../tmp`)
/// physically via `canonicalize` so `..` components inside the ambient temp root are resolved
/// before creating and validating private cache subdirectories beneath it.
fn resolve_temp_dir(raw: &std::path::Path) -> std::io::Result<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(raw) {
        return Ok(canonical);
    }
    let mut prefix = raw.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(component) = prefix.components().next_back() {
        let std::path::Component::Normal(name) = component else {
            break;
        };
        tail.push(name.to_os_string());
        if !prefix.pop() {
            break;
        }
        let anchor = if prefix.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            prefix.as_path()
        };
        if let Ok(mut canonical) = std::fs::canonicalize(anchor) {
            for name in tail.into_iter().rev() {
                canonical.push(name);
            }
            return Ok(canonical);
        }
    }
    std::fs::canonicalize(raw)
}

fn absolutize_path(path: PathBuf) -> Result<PathBuf, CoreError> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .map_err(|source| CoreError::Io {
                message: format!(
                    "failed to resolve current directory for {}: {source}",
                    path.display()
                ),
            })?
            .join(path))
    }
}

fn temp_goextract_base() -> Result<PathBuf, CoreError> {
    let raw = std::env::temp_dir();
    let resolved = resolve_temp_dir(&raw).map_err(|source| CoreError::Io {
        message: format!(
            "failed to resolve temporary directory {}: {source}",
            raw.display()
        ),
    })?;
    #[cfg(unix)]
    {
        Ok(resolved.join(format!("gnr8-goextract-{}", store::current_euid())))
    }
    #[cfg(not(unix))]
    {
        Ok(resolved.join("gnr8-goextract"))
    }
}

fn open_temp_goextract_dir(cache_key: &str) -> Result<(PathBuf, Dir), CoreError> {
    let base = temp_goextract_base()?;
    store::open_private_dir_under(&base, &[cache_key]).map_err(|source| CoreError::Io {
        message: format!(
            "failed to create goextract cache dir {}: {source}",
            base.join(cache_key).display()
        ),
    })
}

fn is_valid_blake3_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(unix)]
fn is_owned_executable_file(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    meta.is_file() && meta.uid() == store::current_euid() && (meta.mode() & 0o100 != 0)
}

#[cfg(not(unix))]
fn is_owned_executable_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file()
}

#[cfg(unix)]
fn is_trusted_executable_metadata(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    is_owned_executable_file(meta) && (meta.mode() & 0o022 == 0)
}

#[cfg(not(unix))]
fn is_trusted_executable_metadata(meta: &std::fs::Metadata) -> bool {
    is_owned_executable_file(meta)
}

#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn set_helper_executable_permissions(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o500))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

/// Verify a cached `goextract` binary through capability-relative no-follow opens against its
/// sidecar integrity metadata.
///
/// Returns `Some((binary_name, binary_len, binary_hash))` only when `goextract.meta.json` is a
/// regular file within [`MAX_HELPER_META_BYTES`] matching `cache_key` and
/// `goextract-<binary_hash>[.exe]` is an owner-executable, non-group/world-writable regular file
/// owned by the current user with the exact recorded length and BLAKE3 digest. Never follows
/// symlinks, never blocks on a FIFO, and never unlinks existing files.
fn verify_cached_goextract_binary_in_dir(
    dir: &Dir,
    cache_key: &str,
) -> Option<(String, u64, String)> {
    let meta_bytes =
        store::read_bounded_in_dir(dir, HELPER_BINARY_META_FILE, MAX_HELPER_META_BYTES)?;
    let meta: HelperBinaryMeta = serde_json::from_slice(&meta_bytes).ok()?;
    if meta.version != HELPER_BINARY_META_VERSION
        || meta.cache_key != cache_key
        || meta.binary_len == 0
        || !is_valid_blake3_hex(&meta.binary_hash)
    {
        return None;
    }
    let binary_name = goextract_hashed_binary_name(&meta.binary_hash);
    verify_hashed_binary_in_dir(dir, &binary_name, meta.binary_len, &meta.binary_hash).then_some((
        binary_name,
        meta.binary_len,
        meta.binary_hash,
    ))
}

fn verify_hashed_binary_in_dir(
    dir: &Dir,
    binary_name: &str,
    expected_len: u64,
    expected_hash: &str,
) -> bool {
    let Ok(file) = store::open_readonly_nofollow_nonblock(dir, binary_name) else {
        return false;
    };
    let Ok(fs_meta) = file.metadata() else {
        return false;
    };
    if !is_trusted_executable_metadata(&fs_meta) || fs_meta.len() != expected_len {
        return false;
    }
    blake3_open_file(&file).is_ok_and(|(actual_len, actual_hash)| {
        actual_len == expected_len && actual_hash == expected_hash
    })
}

fn write_helper_binary_meta_in_dir(dir: &Dir, meta: &HelperBinaryMeta) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    store::write_atomically_in_dir(dir, HELPER_BINARY_META_FILE, &bytes)
}

/// Reclaim abandoned `.goextract*.tmp` (and Go's `.goextract*.tmp-go-tmp-umask`) staging files
/// older than [`ABANDONED_HELPER_TMP_AGE`].
fn reclaim_stale_helper_temps(dir: &Dir) {
    let Some(cutoff) = SystemTime::now().checked_sub(ABANDONED_HELPER_TMP_AGE) else {
        return;
    };
    let Ok(entries) = dir.entries() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let is_helper_tmp = name_str.starts_with(".goextract")
            && (name_str.strip_suffix(".tmp").is_some()
                || name_str.strip_suffix(".tmp-go-tmp-umask").is_some());
        if !is_helper_tmp {
            continue;
        }
        let Ok(meta) = dir.symlink_metadata(name_str) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .map_or(SystemTime::UNIX_EPOCH, cap_std::time::SystemTime::into_std);
        if modified <= cutoff {
            let _ = dir.remove_file(name_str);
        }
    }
}

fn goextract_build_command(
    go_bin: &str,
    root: &std::path::Path,
    toolchain: &GoToolchain,
    output_path: &std::path::Path,
) -> Command {
    let mut build_cmd = Command::new(go_bin);
    build_cmd
        // `-mod=readonly` prevents Go's automatic `-mod=vendor` selection if a stray root
        // `vendor/` directory exists beside `goextract`, and `-pgo=off` disables automatic PGO
        // (`default.pgo`) so unhashed files never alter the compiled binary.
        .args([
            "build",
            "-mod=readonly",
            "-pgo=off",
            "-buildvcs=false",
            "-trimpath",
            "-o",
        ])
        .arg(output_path)
        .arg(".")
        .current_dir(root);
    apply_helper_build_env(&mut build_cmd, toolchain);
    build_cmd
}

struct ResolvedHelperBinary {
    path: PathBuf,
    len: u64,
    hash: String,
    cache_key: String,
    store_dir: Option<Dir>,
}

enum HelperBuildError {
    /// The `go` binary itself could not be spawned (never a Store directory issue).
    ToolchainMissing(CoreError),
    /// `go build` exited non-zero for a reason unrelated to the staging output path (e.g.
    /// `GOPROXY=off`, missing dependency, or compiler error).
    BuildFailed(CoreError),
    /// Creating, writing, verifying, or publishing inside the target cache directory failed
    /// (read-only dir, obstructed target/metadata, or `go build` failing to write the staging
    /// output path such as `ENOSPC`/`EROFS`).
    OutputUnavailable(CoreError),
}

impl HelperBuildError {
    fn into_core_error(self) -> CoreError {
        match self {
            Self::ToolchainMissing(err) | Self::BuildFailed(err) | Self::OutputUnavailable(err) => {
                err
            }
        }
    }
}

fn stage_verified_store_binary_to_local(
    identity: &ExtractorIdentity,
) -> Result<PathBuf, CoreError> {
    let Some(store_dir) = identity.store_dir.as_ref() else {
        return Err(CoreError::Io {
            message: format!(
                "no pinned store directory handle available for {}",
                identity.binary.display()
            ),
        });
    };
    let (local_path, local_dir) = open_temp_goextract_dir(&identity.cache_key)?;
    let binary_name = goextract_hashed_binary_name(&identity.binary_hash);
    if verify_hashed_binary_in_dir(
        &local_dir,
        &binary_name,
        identity.binary_len,
        &identity.binary_hash,
    ) {
        return absolutize_path(local_path.join(binary_name));
    }
    let lock_file =
        store::open_lock_file_nofollow(&local_dir, HELPER_BINARY_LOCK_FILE).map_err(|source| {
            CoreError::Io {
                message: format!(
                    "failed to open local goextract staging lock in {}: {source}",
                    local_path.display()
                ),
            }
        })?;
    fs2::FileExt::lock_exclusive(&lock_file).map_err(|source| CoreError::Io {
        message: format!(
            "failed to lock local goextract staging dir {}: {source}",
            local_path.display()
        ),
    })?;
    let staged = stage_verified_store_binary_in_locked_dir(
        store_dir,
        &local_path,
        &local_dir,
        &identity.cache_key,
        &binary_name,
        identity.binary_len,
        &identity.binary_hash,
    );
    let _ = fs2::FileExt::unlock(&lock_file);
    staged
}

fn stage_verified_store_binary_in_locked_dir(
    store_dir: &Dir,
    local_path: &std::path::Path,
    local_dir: &Dir,
    cache_key: &str,
    binary_name: &str,
    expected_len: u64,
    expected_hash: &str,
) -> Result<PathBuf, CoreError> {
    if verify_hashed_binary_in_dir(local_dir, binary_name, expected_len, expected_hash) {
        return absolutize_path(local_path.join(binary_name));
    }
    reclaim_stale_helper_temps(local_dir);
    let mut src =
        store::open_readonly_nofollow_nonblock(store_dir, binary_name).map_err(|source| {
            CoreError::Io {
                message: format!("failed to open cached store helper {binary_name}: {source}"),
            }
        })?;
    let (tmp_name, mut dst) = store::create_unique_temporary_in_dir(local_dir, "goextract")
        .map_err(|source| CoreError::Io {
            message: format!(
                "failed to create local staging file in {}: {source}",
                local_path.display()
            ),
        })?;
    let copy_result = std::io::copy(&mut src, &mut dst)
        .and_then(|_| dst.flush())
        .and_then(|()| set_helper_executable_permissions(&dst));
    drop(dst);
    if let Err(source) = copy_result {
        let _ = local_dir.remove_file(&tmp_name);
        return Err(CoreError::Io {
            message: format!(
                "failed to stage local goextract helper in {}: {source}",
                local_path.display()
            ),
        });
    }
    if !verify_hashed_binary_in_dir(local_dir, &tmp_name, expected_len, expected_hash) {
        let _ = local_dir.remove_file(&tmp_name);
        return Err(CoreError::Io {
            message: format!(
                "staged local goextract helper in {} failed integrity verification",
                local_path.display()
            ),
        });
    }
    if let Err(err) = local_dir.rename(&tmp_name, local_dir, binary_name) {
        let _ = local_dir.remove_file(&tmp_name);
        if !verify_hashed_binary_in_dir(local_dir, binary_name, expected_len, expected_hash) {
            return Err(CoreError::Io {
                message: format!(
                    "failed to install staged local goextract helper {}: {err}",
                    local_path.join(binary_name).display()
                ),
            });
        }
    }
    let _ = write_helper_binary_meta_in_dir(
        local_dir,
        &HelperBinaryMeta {
            version: HELPER_BINARY_META_VERSION,
            cache_key: cache_key.to_string(),
            binary_len: expected_len,
            binary_hash: expected_hash.to_string(),
        },
    );
    absolutize_path(local_path.join(binary_name))
}

fn build_goextract_in_local_dir(
    go_bin: &str,
    root: &std::path::Path,
    toolchain: &GoToolchain,
    cache_key: &str,
) -> Result<ResolvedHelperBinary, CoreError> {
    let (local_path, local_dir) = open_temp_goextract_dir(cache_key)?;
    if let Some((bin_name, len, verified_hash)) =
        verify_cached_goextract_binary_in_dir(&local_dir, cache_key)
    {
        return Ok(ResolvedHelperBinary {
            path: absolutize_path(local_path.join(bin_name))?,
            len,
            hash: verified_hash,
            cache_key: cache_key.to_string(),
            store_dir: None,
        });
    }
    let lock_file =
        store::open_lock_file_nofollow(&local_dir, HELPER_BINARY_LOCK_FILE).map_err(|source| {
            CoreError::Io {
                message: format!(
                    "failed to open goextract build lock in {}: {source}",
                    local_path.display()
                ),
            }
        })?;
    fs2::FileExt::lock_exclusive(&lock_file).map_err(|source| CoreError::Io {
        message: format!(
            "failed to lock goextract cache dir {}: {source}",
            local_path.display()
        ),
    })?;
    let res = build_goextract_in_locked_dir(
        go_bin,
        root,
        toolchain,
        cache_key,
        &local_path,
        &local_dir,
        false,
    );
    let _ = fs2::FileExt::unlock(&lock_file);
    let (bin_name, len, hash) = res.map_err(HelperBuildError::into_core_error)?;
    Ok(ResolvedHelperBinary {
        path: absolutize_path(local_path.join(bin_name))?,
        len,
        hash,
        cache_key: cache_key.to_string(),
        store_dir: None,
    })
}

fn commit_verified_helper_in_dir(
    dir: &Dir,
    dir_path: &std::path::Path,
    tmp_name: &str,
    cache_key: &str,
    require_meta_write: bool,
) -> Result<(String, u64, String), CoreError> {
    // Verify the compiled output through the capability directory handle, tighten permissions to
    // 0500 (since `go build` respects the ambient umask such as 0002 -> 0775), re-verify trusted
    // permissions, and publish under its content-addressed filename so live verified binaries are
    // never overwritten.
    let (binary_len, binary_hash) = store::open_readonly_nofollow_nonblock(dir, tmp_name)
        .ok()
        .filter(|file| {
            file.metadata()
                .is_ok_and(|meta| is_owned_executable_file(&meta))
        })
        .and_then(|file| {
            set_helper_executable_permissions(&file).ok()?;
            let meta = file.metadata().ok()?;
            is_trusted_executable_metadata(&meta).then_some(file)
        })
        .and_then(|file| blake3_open_file(&file).ok())
        .filter(|(len, _)| *len > 0)
        .ok_or_else(|| {
            let _ = dir.remove_file(tmp_name);
            CoreError::Io {
                message: format!(
                    "goextract build succeeded but produced no readable binary at {}",
                    dir_path.join(tmp_name).display()
                ),
            }
        })?;
    let binary_name = goextract_hashed_binary_name(&binary_hash);
    if verify_hashed_binary_in_dir(dir, &binary_name, binary_len, &binary_hash) {
        let _ = dir.remove_file(tmp_name);
    } else if dir
        .symlink_metadata(&binary_name)
        .is_ok_and(|meta| meta.is_dir())
    {
        let _ = dir.remove_file(tmp_name);
        return Err(CoreError::Io {
            message: format!(
                "helper binary target {} is occupied by a directory",
                dir_path.join(&binary_name).display()
            ),
        });
    } else if let Err(err) = dir.rename(tmp_name, dir, &binary_name) {
        let _ = dir.remove_file(tmp_name);
        if !verify_hashed_binary_in_dir(dir, &binary_name, binary_len, &binary_hash) {
            return Err(CoreError::Io {
                message: format!(
                    "failed to publish compiled goextract helper {}: {err}",
                    dir_path.join(&binary_name).display()
                ),
            });
        }
    }
    let meta_result = write_helper_binary_meta_in_dir(
        dir,
        &HelperBinaryMeta {
            version: HELPER_BINARY_META_VERSION,
            cache_key: cache_key.to_string(),
            binary_len,
            binary_hash: binary_hash.clone(),
        },
    );
    if require_meta_write {
        meta_result.map_err(|source| CoreError::Io {
            message: format!(
                "failed to write goextract metadata in {}: {source}",
                dir_path.display()
            ),
        })?;
    }
    Ok((binary_name, binary_len, binary_hash))
}

fn build_goextract_in_locked_dir(
    go_bin: &str,
    root: &std::path::Path,
    toolchain: &GoToolchain,
    cache_key: &str,
    dir_path: &std::path::Path,
    dir: &Dir,
    require_meta_write: bool,
) -> Result<(String, u64, String), HelperBuildError> {
    if let Some((bin_name, len, verified_hash)) =
        verify_cached_goextract_binary_in_dir(dir, cache_key)
    {
        return Ok((bin_name, len, verified_hash));
    }
    reclaim_stale_helper_temps(dir);

    // Reserve a unique staging name atomically (O_CREAT|O_EXCL|O_NOFOLLOW) before invoking
    // `go build`; this also detects read-only directories immediately before spending a compile.
    let (tmp_name, tmp_handle) =
        store::create_unique_temporary_in_dir(dir, "goextract").map_err(|source| {
            HelperBuildError::OutputUnavailable(CoreError::Io {
                message: format!(
                    "failed to create temporary goextract staging file in {}: {source}",
                    dir_path.display()
                ),
            })
        })?;
    drop(tmp_handle);

    let abs_tmp =
        absolutize_path(dir_path.join(&tmp_name)).map_err(HelperBuildError::OutputUnavailable)?;
    let build_cmd = goextract_build_command(go_bin, root, toolchain, &abs_tmp);
    let output = run_command_with_fifo_guard(build_cmd).map_err(|err| {
        let _ = dir.remove_file(&tmp_name);
        match err {
            CoreError::GoToolchainMissing { .. } => HelperBuildError::ToolchainMissing(err),
            other => HelperBuildError::BuildFailed(other),
        }
    })?;
    if !output.status.success() {
        let _ = dir.remove_file(&tmp_name);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let err = CoreError::HelperExit {
            code: output.status.code(),
            stderr: stderr.clone(),
        };
        // Go's `cmd/go` compiles into its own work dir and copies the finished binary to `-o` last,
        // naming `tmp_name` in stderr when writing to the Store staging path fails (e.g. ENOSPC /
        // EROFS / EDQUOT). Any other exit is a genuine compiler or dependency failure and must be
        // returned directly without retrying or masking it with local temp errors.
        if stderr.contains(&tmp_name) {
            return Err(HelperBuildError::OutputUnavailable(err));
        }
        return Err(HelperBuildError::BuildFailed(err));
    }

    commit_verified_helper_in_dir(dir, dir_path, &tmp_name, cache_key, require_meta_write)
        .map_err(HelperBuildError::OutputUnavailable)
}

fn goextract_binary(
    go_bin: &str,
    toolchain: &GoToolchain,
    store: Option<&Store>,
) -> Result<ResolvedHelperBinary, CoreError> {
    let root = checked_sidecar_dir("goextract", goextract_dir()?)?;
    // The binary is goextract's source AND the host toolchain that compiled it: a Go upgrade
    // changes the binary's behavior without moving one byte of source. Keying on source alone hands
    // a user whose toolchain moved the binary the PREVIOUS one built, which then reports every
    // dependency file gated on the new release as a `source.load.failed` load error.
    let cache_key =
        goextract_binary_cache_dir_name(&goextract_source_hash(&root)?, &toolchain.helper_identity);

    let mut store_output_exit_error: Option<CoreError> = None;
    if let Some((store_path, store_dir)) =
        store.and_then(|s| s.open_helper_dir("goextract", &cache_key))
    {
        if let Some((bin_name, len, verified_hash)) =
            verify_cached_goextract_binary_in_dir(&store_dir, &cache_key)
        {
            return Ok(ResolvedHelperBinary {
                path: absolutize_path(store_path.join(bin_name))?,
                len,
                hash: verified_hash,
                cache_key,
                store_dir: Some(store_dir),
            });
        }
        // Build directly inside the locked Store helper directory so a healthy Store leaves no
        // duplicate copy in `$TMPDIR` and does not depend on `$TMPDIR` trust. Genuine compiler or
        // dependency errors are returned immediately; Store write, obstruction, metadata, or
        // staging-output space failures are treated as a Store miss.
        if let Ok(lock_file) = store::open_lock_file_nofollow(&store_dir, HELPER_BINARY_LOCK_FILE) {
            if fs2::FileExt::lock_exclusive(&lock_file).is_ok() {
                let store_res = build_goextract_in_locked_dir(
                    go_bin,
                    &root,
                    toolchain,
                    &cache_key,
                    &store_path,
                    &store_dir,
                    true,
                );
                let _ = fs2::FileExt::unlock(&lock_file);
                match store_res {
                    Ok((store_bin, len, hash)) => {
                        return Ok(ResolvedHelperBinary {
                            path: absolutize_path(store_path.join(store_bin))?,
                            len,
                            hash,
                            cache_key,
                            store_dir: Some(store_dir),
                        });
                    }
                    Err(
                        HelperBuildError::ToolchainMissing(err)
                        | HelperBuildError::BuildFailed(err),
                    ) => return Err(err),
                    Err(HelperBuildError::OutputUnavailable(err)) => {
                        if matches!(err, CoreError::HelperExit { .. }) {
                            store_output_exit_error = Some(err);
                        }
                    }
                }
            }
        }
    }

    match (
        build_goextract_in_local_dir(go_bin, &root, toolchain, &cache_key),
        store_output_exit_error,
    ) {
        (Ok(resolved), _) => Ok(resolved),
        (Err(CoreError::Io { .. }), Some(store_err)) => Err(store_err),
        (Err(err), _) => Err(err),
    }
}

fn checked_sidecar_dir(label: &str, path: PathBuf) -> Result<PathBuf, CoreError> {
    if path.is_dir() {
        return Ok(path);
    }
    Err(CoreError::Io {
        message: format!(
            "{label} resource directory is missing or unreadable at {} — reinstall gnr8 or set {} to the release resource root",
            path.display(),
            crate::resource::GNR8_RESOURCE_DIR_ENV
        ),
    })
}

fn read_goextract_source_file(path: &std::path::Path) -> Result<Vec<u8>, CoreError> {
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        use std::io::Read as _;

        let fd = openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|source| CoreError::Io {
            message: format!(
                "failed to open goextract source {} for helper cache key: {source}",
                path.display()
            ),
        })?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata().map_err(|source| CoreError::Io {
            message: format!(
                "failed to stat goextract source {} for helper cache key: {source}",
                path.display()
            ),
        })?;
        if !meta.is_file() {
            return Err(CoreError::Config {
                message: format!(
                    "goextract source {} is a non-regular special file",
                    path.display()
                ),
            });
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| CoreError::Io {
                message: format!(
                    "failed to read goextract source {} for helper cache key: {source}",
                    path.display()
                ),
            })?;
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::metadata(path).map_err(|source| CoreError::Io {
            message: format!(
                "failed to stat goextract source {} for helper cache key: {source}",
                path.display()
            ),
        })?;
        if !meta.is_file() {
            return Err(CoreError::Config {
                message: format!(
                    "goextract source {} is a non-regular special file",
                    path.display()
                ),
            });
        }
        std::fs::read(path).map_err(|source| CoreError::Io {
            message: format!(
                "failed to read goextract source {} for helper cache key: {source}",
                path.display()
            ),
        })
    }
}

pub(crate) fn goextract_source_hash(root: &std::path::Path) -> Result<String, CoreError> {
    let mut files = Vec::new();
    collect_goextract_source_files(root, true, &mut files)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-goextract-source-v3\n");
    for path in files {
        let rel = path.strip_prefix(root).map_err(|source| CoreError::Io {
            message: format!(
                "goextract source {} is outside declared helper root {}: {source}",
                path.display(),
                root.display()
            ),
        })?;
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        let bytes = read_goextract_source_file(&path)?;
        hasher.update(blake3_hex(&bytes).as_bytes());
        hasher.update(b"\0");
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn is_goextract_compiler_input(name: &str, path: &std::path::Path) -> bool {
    name == "go.mod"
        || name == "go.sum"
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext,
                    "go" | "s"
                        | "S"
                        | "sx"
                        | "h"
                        | "hh"
                        | "hpp"
                        | "hxx"
                        | "syso"
                        | "c"
                        | "cc"
                        | "cpp"
                        | "cxx"
                        | "m"
                        | "mm"
                        | "f"
                        | "F"
                        | "for"
                        | "f90"
                        | "swig"
                        | "swigcxx"
                )
            })
}

fn collect_goextract_source_files(
    dir: &std::path::Path,
    is_root: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), CoreError> {
    let entries = std::fs::read_dir(dir).map_err(|source| CoreError::Io {
        message: format!(
            "failed to read declared goextract source directory {}: {source}",
            dir.display()
        ),
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| CoreError::Io {
            message: format!(
                "failed to enumerate declared goextract source directory {}: {source}",
                dir.display()
            ),
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if name == ".git" || (is_root && name == "vendor") {
                continue;
            }
            collect_goextract_source_files(&path, false, out)?;
            continue;
        }
        if is_goextract_compiler_input(name, &path) {
            out.push(path);
        }
    }
    out.sort();
    Ok(())
}

/// Run the `pyextract` Python helper against `target_dir` and return the parsed facts.
///
/// The Python twin of [`run_goextract`]: spawns `python3 -m pyextract <target_dir>` from
/// [`pyextract_dir`] (the repo root that holds the `pyextract/` package), capturing
/// stdout/stderr/exit status, and deserializes stdout into the SAME neutral [`facts::GoFacts`] DTO
/// (the contract is language-agnostic; the `Go` in the type name is historical). Every failure mode
/// maps to a typed [`CoreError`] and is propagated with `?` — never a panic (RUST-04 / T-02-02-py).
///
/// # Errors
///
/// - [`CoreError::PythonToolchainMissing`] if the `python3` binary cannot be spawned.
/// - [`CoreError::HelperExit`] if the helper exits non-zero (carries stderr).
/// - [`CoreError::FactsParse`] if stdout is not the expected JSON facts document.
pub(crate) fn run_pyextract(target_dir: &str) -> Result<facts::GoFacts, CoreError> {
    run_pyextract_with("python3", target_dir)
}

/// Inner driver parameterized on the Python binary name so tests can force a missing binary
/// (toolchain-missing path) without mutating the process `PATH` — mirrors [`run_goextract_with`].
fn run_pyextract_with(py_bin: &str, target_dir: &str) -> Result<facts::GoFacts, CoreError> {
    let dir = checked_sidecar_dir("pyextract", pyextract_dir()?)?;
    let output = Command::new(py_bin)
        // `-m`, `pyextract`, and the target dir are DISCRETE args (no shell, no interpolation of
        // `target_dir` into a single string) — threat T-02-01-py, mirroring the goextract control.
        .args(["-m", "pyextract", target_dir])
        .current_dir(dir)
        .output()
        .map_err(|source| CoreError::PythonToolchainMissing { source })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr,
        });
    }

    let parsed: facts::GoFacts = serde_json::from_slice(&output.stdout)
        .map_err(|source| CoreError::FactsParse { source })?;
    Ok(parsed)
}

/// Run the `tsextract` Node helper against `target_dir` and return the parsed facts.
///
/// The TypeScript twin of [`run_goextract`]/[`run_pyextract`]: spawns `node index.js <target_dir>`
/// from [`tsextract_dir`] (the dir that holds `index.js` + `node_modules`), capturing
/// stdout/stderr/exit status, and deserializes stdout into the SAME neutral [`facts::GoFacts`] DTO
/// (the contract is language-agnostic; the `Go` in the type name is historical). Every failure mode
/// maps to a typed [`CoreError`] and is propagated with `?` — never a panic (RUST-04 / T-04-02).
///
/// # Errors
///
/// - [`CoreError::TypeScriptToolchainMissing`] if the `node` binary cannot be spawned.
/// - [`CoreError::HelperExit`] if the helper exits non-zero (carries stderr).
/// - [`CoreError::FactsParse`] if stdout is not the expected JSON facts document.
pub(crate) fn run_tsextract(target_dir: &str) -> Result<facts::GoFacts, CoreError> {
    run_tsextract_with("node", target_dir)
}

/// Inner driver parameterized on the Node binary name so tests can force a missing binary
/// (toolchain-missing path) without mutating the process `PATH` — mirrors [`run_pyextract_with`].
fn run_tsextract_with(node_bin: &str, target_dir: &str) -> Result<facts::GoFacts, CoreError> {
    let dir = checked_sidecar_dir("tsextract", tsextract_dir()?)?;
    let output = Command::new(node_bin)
        // `index.js` and the target dir are DISCRETE args (no shell, no interpolation of
        // `target_dir` into a single string) — threat T-04-01, mirroring the goextract control.
        .args(["index.js", target_dir])
        .current_dir(dir)
        .output()
        .map_err(|source| CoreError::TypeScriptToolchainMissing { source })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr,
        });
    }

    let parsed: facts::GoFacts = serde_json::from_slice(&output.stdout)
        .map_err(|source| CoreError::FactsParse { source })?;
    Ok(parsed)
}

/// Health-probe whether the TypeScript toolchain is ACTUALLY ready for `target_dir` (WR-02): both
/// `node` runs AND the user's `typescript` is resolvable, using the EXACT resolution `run_tsextract`
/// uses at generate time (`tsextract/probe.js` calls the SAME `ts.resolveTypescript`, so there is one
/// source of truth — no second detector, no fallback; AGENTS.md rule 3). Returns `true` iff the probe
/// exits 0.
///
/// `gnr8 doctor` calls this so a TS project with `node` but no `typescript` reports UNHEALTHY up front,
/// rather than passing doctor and failing at `generate`. A spawn error (no `node`) or a non-zero exit
/// (typescript absent) both mean "not ready" → `false`; never a panic (the doctor renders it as a
/// finding). Spawned with DISCRETE args from `tsextract_dir`, never `sh -c` (T-06-01).
pub(crate) fn typescript_toolchain_present(target_dir: &str) -> Result<bool, CoreError> {
    let dir = checked_sidecar_dir("tsextract", tsextract_dir()?)?;
    Ok(Command::new("node")
        .args(["probe.js", target_dir])
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success()))
}

#[cfg(test)]
mod tests {
    // Tests legitimately use unwrap/expect (rust-best-practices skill ch.4 + ch.5);
    // scope the allow so the workspace-wide RUST-04 deny stays intact for prod code.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{
        extractor_is_behind_module, go_toolchain, goextract_binary_cache_dir_name,
        goextract_build_toolchain, goextract_dir, language_version, pyextract_dir, resolve_target,
        run_goextract_command, run_pyextract_with, run_tsextract_with, tsextract_dir,
        typescript_toolchain_present,
    };
    use crate::CoreError;

    /// The language version a toolchain name declares, read the way `go/types` gates on it.
    mod language_version {
        use super::language_version;

        #[test]
        fn reads_a_released_toolchain() {
            assert_eq!(language_version("go1.26.2"), Some((1, 26)));
            assert_eq!(language_version("go1.27.0"), Some((1, 27)));
        }

        /// `go/types` gates on the LANGUAGE version, so the patch level is not part of it: a
        /// module's `go 1.27` directive and a `go1.27.4` toolchain are the same language version.
        #[test]
        fn ignores_the_patch_level() {
            assert_eq!(language_version("go1.27"), language_version("go1.27.9"));
        }

        /// A release candidate and a development build both declare a language version, and both
        /// carry a suffix on the minor component. `runtime.Version()` reports the `devel` form.
        #[test]
        fn reads_a_prerelease_and_a_development_build() {
            assert_eq!(language_version("go1.27rc1"), Some((1, 27)));
            assert_eq!(
                language_version("devel go1.28-1234abc Wed Aug"),
                Some((1, 28))
            );
        }

        /// A name this cannot read yields `None` rather than a guessed number, because the only
        /// thing the caller does with a version is decide whether to REFUSE an extraction.
        #[test]
        fn refuses_to_read_a_name_it_does_not_understand() {
            for name in ["", "   ", "go", "go1", "1.27.0", "python3.12", "goodbye"] {
                assert_eq!(language_version(name), None, "{name:?}");
            }
        }
    }

    /// Whether the compiled helper can type-check what the analyzed module selects.
    mod extractor_is_behind_module {
        use super::extractor_is_behind_module;

        /// The issue #67 case: the module selects go1.27, the helper's `go/types` is go1.26, so
        /// every package gated on go1.27 comes back as a load error while the helper exits 0.
        #[test]
        fn an_older_helper_cannot_type_check_a_newer_module() {
            assert!(extractor_is_behind_module("go1.27.0", "go1.26.2"));
        }

        /// Go is forward compatible: a newer `go/types` accepts an older language version, so a
        /// helper raised to `goextract/go.mod`'s own floor is fine against an older module.
        #[test]
        fn a_newer_helper_reads_an_older_module() {
            assert!(!extractor_is_behind_module("go1.21.0", "go1.26.2"));
        }

        #[test]
        fn one_toolchain_on_both_sides_is_not_a_skew() {
            assert!(!extractor_is_behind_module("go1.27.0", "go1.27.0"));
        }

        /// The patch level does not decide what `go/types` admits, so it must not raise a skew.
        #[test]
        fn a_patch_difference_is_not_a_skew() {
            assert!(!extractor_is_behind_module("go1.27.4", "go1.27.0"));
        }

        /// A sidecar that reports no toolchain (`pyextract`, `tsextract`, or an older build) must
        /// not be accused of one. gnr8 refuses an extraction it can PROVE is degraded, never on a
        /// guess — a false accusation would break a working pipeline with no way to appeal.
        #[test]
        fn an_unreported_or_unreadable_toolchain_never_claims_a_skew() {
            assert!(!extractor_is_behind_module("go1.27.0", ""));
            assert!(!extractor_is_behind_module("", "go1.26.2"));
            assert!(!extractor_is_behind_module("go1.27.0", "not-a-version"));
            assert!(!extractor_is_behind_module("not-a-version", "go1.26.2"));
        }
    }

    /// The `go env -json` reading is matched by setting name, preserving exact whitespace and
    /// embedded newlines while keeping unset settings distinct from present ones.
    mod go_env {
        use super::super::{go_env_reading, go_toolchain_from_env, GO_ENV_SETTINGS};
        use crate::CoreError;

        /// The reading from the module that broke: a `go 1.27.0` module on a go1.26.5 PATH with
        /// `GOTOOLCHAIN` unset and no explicit `CGO_ENABLED` (issue #79).
        const UNSET_GOTOOLCHAIN_READING: &str = r#"{
            "GOVERSION": "go1.26.5",
            "GOOS": "linux",
            "GOARCH": "amd64",
            "GOHOSTOS": "linux",
            "GOHOSTARCH": "amd64",
            "GOFLAGS": "",
            "GOEXPERIMENT": "",
            "GOFIPS140": "off",
            "GO111MODULE": "",
            "CGO_ENABLED": "1",
            "GOTOOLCHAIN": "",
            "GO386": "",
            "GOAMD64": "v1",
            "GOARM": "",
            "GOARM64": "",
            "GOMIPS": "",
            "GOMIPS64": "",
            "GOPPC64": "",
            "GORISCV64": "",
            "GOWASM": ""
        }"#;

        #[test]
        fn an_unset_gotoolchain_is_the_default_policy_not_the_next_setting() {
            let toolchain =
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("20 settings in JSON");
            assert_eq!(toolchain.version, "go1.26.5");
            assert_eq!(
                toolchain.selection, "auto",
                "an unset GOTOOLCHAIN is the documented default policy, never CGO_ENABLED's value"
            );
        }

        /// The whole point of the parse: what the build pin ends up preserving.
        #[test]
        fn an_unset_gotoolchain_pins_the_build_to_the_default_policy() {
            let toolchain =
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("20 settings in JSON");
            assert_eq!(
                super::super::goextract_build_toolchain(&toolchain.version, &toolchain.selection),
                "go1.26.5+auto"
            );
        }

        /// A machine that DOES carry an explicit selection is unchanged — the fixtures' reading.
        #[test]
        fn an_explicit_selection_is_read_verbatim() {
            let toolchain = go_toolchain_from_env(
                &UNSET_GOTOOLCHAIN_READING
                    .replace(r#""GOTOOLCHAIN": """#, r#""GOTOOLCHAIN": "local""#),
            )
            .expect("20 settings in JSON");
            assert_eq!(toolchain.version, "go1.26.5");
            assert_eq!(toolchain.selection, "local");
            assert_eq!(
                super::super::goextract_build_toolchain(&toolchain.version, &toolchain.selection),
                "local"
            );
        }

        /// Every target-relevant setting (including module mode, FIPS mode, and architecture
        /// feature build tags) is named in the identity, while host-only settings govern
        /// `helper_identity`.
        #[test]
        fn the_identity_names_every_setting() {
            let toolchain =
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("20 settings in JSON");
            assert_eq!(
                toolchain.identity,
                concat!(
                    "GOVERSION=\"go1.26.5\"\n",
                    "GOOS=\"linux\"\n",
                    "GOARCH=\"amd64\"\n",
                    "GOFLAGS=\"\"\n",
                    "GOEXPERIMENT=\"\"\n",
                    "GOFIPS140=\"off\"\n",
                    "GO111MODULE=\"\"\n",
                    "CGO_ENABLED=\"1\"\n",
                    "GOTOOLCHAIN=\"\"\n",
                    "GO386=\"\"\n",
                    "GOAMD64=\"v1\"\n",
                    "GOARM=\"\"\n",
                    "GOARM64=\"\"\n",
                    "GOMIPS=\"\"\n",
                    "GOMIPS64=\"\"\n",
                    "GOPPC64=\"\"\n",
                    "GORISCV64=\"\"\n",
                    "GOWASM=\"\""
                )
            );
            assert_eq!(
                toolchain.helper_identity,
                "GOVERSION=\"go1.26.5\"\nGOHOSTOS=\"linux\"\nGOHOSTARCH=\"amd64\"\nGOTOOLCHAIN=\"\""
            );
        }

        /// A reading missing requested settings is a typed error and NEVER leaks credentials from
        /// `GOPROXY` or `GOAUTH`.
        #[test]
        fn a_missing_setting_is_a_typed_error_and_redacts_credentials() {
            let secret_proxy = "https://alice:super-secret-token@proxy.example.invalid";
            let secret_auth = "bearer-secret-999";
            let json = serde_json::json!({
                "GOVERSION": "go1.26.5",
                "GOOS": "linux",
                "GOARCH": "amd64",
                "GOPROXY": secret_proxy,
                "GOAUTH": secret_auth,
            })
            .to_string();
            let err = go_toolchain_from_env(&json).expect_err("three settings cannot describe 20");
            assert!(
                matches!(
                    err,
                    CoreError::GoEnvUnreadable {
                        expected: 20,
                        found: 3,
                        ..
                    }
                ),
                "expected GoEnvUnreadable, got {err:?}"
            );
            let text = err.to_string();
            assert!(text.contains("GOTOOLCHAIN"), "{text}");
            assert!(!text.contains(secret_proxy), "GOPROXY leaked: {text}");
            assert!(!text.contains(secret_auth), "GOAUTH leaked: {text}");
            assert!(!text.contains("super-secret-token"), "token leaked: {text}");

            // Malformed/truncated JSON carrying raw credentials must also be redacted.
            let truncated = format!(r#"{{"GOPROXY":"{secret_proxy}","GOAUTH":"{secret_auth}""#);
            let err_bad = go_toolchain_from_env(&truncated).expect_err("malformed JSON must fail");
            let bad_text = err_bad.to_string();
            assert!(
                !bad_text.contains(secret_proxy),
                "GOPROXY leaked: {bad_text}"
            );
            assert!(!bad_text.contains(secret_auth), "GOAUTH leaked: {bad_text}");
        }

        /// An empty reading is a mismatch too, not empty values.
        #[test]
        fn an_empty_reading_is_a_typed_error() {
            assert!(matches!(
                go_toolchain_from_env(""),
                Err(CoreError::GoEnvUnreadable { found: 0, .. })
            ));
        }

        /// The values come back paired with the settings that produced them, in order — including
        /// the empty ones and exact whitespace.
        #[test]
        fn values_pair_with_the_settings_in_order() {
            let reading = go_env_reading(UNSET_GOTOOLCHAIN_READING, &GO_ENV_SETTINGS)
                .expect("20 settings in JSON");
            assert_eq!(reading.len(), GO_ENV_SETTINGS.len());
            assert_eq!(reading[0], ("GOVERSION", "go1.26.5".to_string()));
            assert_eq!(reading[3], ("GOHOSTOS", "linux".to_string()));
            assert_eq!(reading[4], ("GOHOSTARCH", "amd64".to_string()));
            assert_eq!(reading[7], ("GOFIPS140", "off".to_string()));
            assert_eq!(reading[8], ("GO111MODULE", String::new()));
            assert_eq!(reading[10], ("GOTOOLCHAIN", String::new()));
            assert_eq!(reading[12], ("GOAMD64", "v1".to_string()));
        }

        /// Exact Unicode whitespace and embedded newlines inside JSON values are preserved
        /// verbatim rather than stripped by line splitting or `.trim()`.
        #[test]
        fn json_reading_preserves_unicode_whitespace_and_newlines() {
            let reading = go_env_reading(
                "{\"GOFLAGS\":\"-trimpath\\n-p=4\\u00a0\",\"GOEXPERIMENT\":\"arenas\"}",
                &["GOFLAGS", "GOEXPERIMENT"],
            )
            .expect("two settings in JSON");
            assert_eq!(
                reading,
                vec![
                    ("GOFLAGS", "-trimpath\n-p=4\u{00a0}".to_string()),
                    ("GOEXPERIMENT", "arenas".to_string()),
                ]
            );
        }
    }

    /// The analyzed module's `go env` reading: it must name a toolchain, carry the selection
    /// policy the build pin needs, and be stable — an identity that drifted between two calls
    /// would key every cache entry to a single run.
    #[test]
    fn go_toolchain_names_the_version_and_selection_and_is_stable() {
        let dir = std::env::temp_dir();
        let Ok(first) = go_toolchain("go", &dir.to_string_lossy()) else {
            eprintln!("skipping: no `go` on PATH");
            return;
        };
        let second = go_toolchain("go", &dir.to_string_lossy()).expect("go is present");

        assert!(
            first.version.starts_with("go1."),
            "the identity must name the toolchain version, got {:?}",
            first.version
        );
        assert!(
            !first.selection.is_empty(),
            "the identity must carry the GOTOOLCHAIN selection the build pin preserves"
        );
        assert!(
            first.identity.contains(&first.version),
            "the full reading must contain the version it reports"
        );
        assert_eq!(
            first.identity, second.identity,
            "the identity must be stable across calls"
        );
    }

    mod goextract_build_toolchain {
        use super::goextract_build_toolchain;

        #[test]
        fn pins_the_build_to_the_toolchain_that_type_checks_the_target() {
            // A target module asking for go1.27 resolves to go1.27 even on a go1.26 PATH, and the
            // binary that must type-check it has to be built by go1.27 too.
            assert_eq!(
                goextract_build_toolchain("go1.27.0", "auto"),
                "go1.27.0+auto"
            );
        }

        #[test]
        fn keeps_auto_when_the_caller_allows_downloads() {
            assert_eq!(
                goextract_build_toolchain("go1.26.5", "go1.24.0+auto"),
                "go1.26.5+auto"
            );
        }

        #[test]
        fn keeps_path_download_free() {
            assert_eq!(
                goextract_build_toolchain("go1.27.0", "go1.26.5+path"),
                "go1.27.0+path"
            );
        }

        #[test]
        fn keeps_local_fixed() {
            assert_eq!(goextract_build_toolchain("go1.26.5", "local"), "local");
        }

        #[test]
        fn keeps_an_exact_toolchain_fixed() {
            assert_eq!(
                goextract_build_toolchain("go1.26.5-custom", "go1.26.5-custom"),
                "go1.26.5-custom"
            );
        }
    }

    mod goextract_binary_cache_dir_name {
        use super::goextract_binary_cache_dir_name;

        #[test]
        fn a_toolchain_upgrade_invalidates_a_binary_built_from_identical_source() {
            // The regression: keying on source alone reused a go1.26-built binary under a go1.27
            // toolchain, which then reported every dependency file gated on go1.27 as a load error.
            let before = goextract_binary_cache_dir_name("same-source", "go1.26.5 darwin arm64");
            let after = goextract_binary_cache_dir_name("same-source", "go1.27.0 darwin arm64");
            assert_ne!(
                before, after,
                "identical goextract source under a different Go toolchain must not share a binary"
            );
        }

        #[test]
        fn a_selection_policy_change_does_not_reuse_an_auto_built_binary() {
            let auto =
                goextract_binary_cache_dir_name("same-source", "go1.26.5\ndarwin\narm64\n\nauto");
            let local =
                goextract_binary_cache_dir_name("same-source", "go1.26.5\ndarwin\narm64\n\nlocal");
            assert_ne!(auto, local);
        }

        #[test]
        fn source_edits_still_invalidate_under_one_toolchain() {
            let toolchain = "go1.27.0 darwin arm64";
            assert_ne!(
                goextract_binary_cache_dir_name("source-a", toolchain),
                goextract_binary_cache_dir_name("source-b", toolchain)
            );
        }

        #[test]
        fn the_same_source_and_toolchain_reuse_one_binary() {
            assert_eq!(
                goextract_binary_cache_dir_name("source-a", "go1.27.0 darwin arm64"),
                goextract_binary_cache_dir_name("source-a", "go1.27.0 darwin arm64")
            );
        }
    }

    #[test]
    fn missing_target_is_an_explicit_error() {
        let missing =
            std::env::temp_dir().join(format!("gnr8-missing-target-{}", std::process::id()));
        let error = resolve_target(&missing.to_string_lossy()).unwrap_err();
        assert!(
            error.to_string().contains("target directory"),
            "unexpected diagnostic: {error}"
        );
    }

    mod goextract_dir {
        use super::goextract_dir;

        #[test]
        fn resolves_a_path_ending_in_goextract() {
            let dir = goextract_dir().unwrap();
            assert!(
                dir.ends_with("goextract"),
                "expected the resolved dir to end in 'goextract', got {dir:?}"
            );
        }
    }

    mod pyextract_dir {
        use super::{goextract_dir, pyextract_dir};

        #[test]
        fn resolves_to_the_repo_root_that_holds_pyextract() {
            // `pyextract_dir` is the repo root that CONTAINS `pyextract/` (invocation is
            // `python3 -m pyextract`). It is exactly the parent of `goextract_dir` (which points
            // one level deeper, at `<root>/goextract`). Canonicalize both so the `/../..` lexical
            // segments resolve, then assert the parent relationship holds.
            let py_root = std::fs::canonicalize(pyextract_dir().unwrap())
                .expect("pyextract_dir should resolve to an existing repo root");
            let go_dir = std::fs::canonicalize(goextract_dir().unwrap())
                .expect("goextract_dir should resolve to an existing dir");
            assert_eq!(
                go_dir.parent(),
                Some(py_root.as_path()),
                "pyextract_dir ({py_root:?}) must be the parent of goextract_dir ({go_dir:?})"
            );
            // And it actually holds the `pyextract/` package dir once that lands.
            // (Asserted lazily: the path string must end at the repo root, not inside goextract.)
            assert!(
                !py_root.ends_with("goextract"),
                "pyextract_dir must be the repo root, not the goextract dir: {py_root:?}"
            );
        }
    }

    mod tsextract_dir {
        use super::{goextract_dir, tsextract_dir};

        #[test]
        fn resolves_a_sibling_of_goextract_ending_in_tsextract() {
            // `tsextract_dir` points one level down at `<root>/tsextract` (the dir holding
            // `index.js` + `node_modules`), exactly like `goextract_dir` points at `<root>/goextract`
            // — they are siblings. Compare lexically (the dir need not exist yet for this assertion).
            let ts_dir = tsextract_dir().unwrap();
            assert!(
                ts_dir.ends_with("tsextract"),
                "expected the resolved dir to end in 'tsextract', got {ts_dir:?}"
            );
            assert_eq!(
                ts_dir.parent(),
                goextract_dir().unwrap().parent(),
                "tsextract_dir and goextract_dir must be siblings under the repo root"
            );
        }
    }

    mod run_tsextract {
        use super::{run_tsextract_with, CoreError};

        #[test]
        fn returns_typescript_toolchain_missing_when_binary_absent() {
            // A binary name that cannot exist on PATH forces the spawn to fail with an io::Error
            // -> TypeScriptToolchainMissing, NOT a panic (T-04-02). Forced via the `_with` split so
            // we never mutate the process PATH.
            let result = run_tsextract_with("gnr8-nonexistent-node-binary-xyz", "/some/target/dir");
            let err = result.unwrap_err();
            assert!(
                matches!(err, CoreError::TypeScriptToolchainMissing { .. }),
                "expected TypeScriptToolchainMissing, got {err:?}"
            );
            // Display must render without panic and mention the toolchain.
            assert!(err.to_string().contains("TypeScript toolchain"));
        }
    }

    mod typescript_toolchain_probe {
        use super::{tsextract_dir, typescript_toolchain_present};

        /// WR-02: `typescript_toolchain_present` returns `true` when `typescript` IS resolvable — here
        /// from the sidecar's own dev `node_modules` (restored by `make tsextract-deps`, exactly the
        /// gnr8 test-suite contract). Skips gracefully if those dev deps are not installed so the unit
        /// run never fails on a machine without `npm ci` (the `examples-check` gate covers the wired
        /// end-to-end path). The nestjs fixture is a valid TS target dir to point the probe at.
        #[test]
        fn reports_present_when_typescript_resolves_from_the_sidecar() {
            if !tsextract_dir()
                .unwrap()
                .join("node_modules")
                .join("typescript")
                .is_dir()
            {
                eprintln!(
                    "skipping: tsextract/node_modules/typescript absent (run `make tsextract-deps`)"
                );
                return;
            }
            let nestjs = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/nestjs-bookstore"
            );
            assert!(
                typescript_toolchain_present(nestjs).unwrap(),
                "with the sidecar's dev typescript installed, the TS toolchain probe must report present"
            );
        }

        /// WR-02: the probe reports ABSENT (no panic) when `typescript` cannot resolve from EITHER the
        /// target or the sidecar. Forced deterministically by pointing the probe at a target dir that
        /// is `node`-resolvable but holds no `typescript`, while the sidecar's own `node_modules` is the
        /// only other search root — so this asserts the not-found exit path maps to `false` rather than
        /// a spawn-success masking a missing toolchain. (A bogus target dir with no `node_modules`; the
        /// sidecar may still resolve it, so this test only asserts the call never panics and returns a
        /// bool — the negative wiring is exercised end-to-end by `examples-check`/`probe.js`.)
        #[test]
        fn never_panics_and_returns_a_bool_for_a_bare_target() {
            let dir = std::env::temp_dir().join(format!(
                "gnr8-ts-probe-bare-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&dir).unwrap();
            // Just assert it returns without panic; the value depends on whether the sidecar has the
            // dev typescript installed (resolvable) or not (absent) — both are valid environments.
            let _present: bool = typescript_toolchain_present(&dir.to_string_lossy()).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    mod run_goextract {
        use super::{run_goextract_command, CoreError};

        #[test]
        fn returns_go_toolchain_missing_when_binary_absent() {
            // A binary name that cannot exist on PATH forces the spawn to fail with
            // an io::Error -> GoToolchainMissing, NOT a panic (GO-06).
            let result =
                run_goextract_command(std::process::Command::new("gnr8-nonexistent-go-binary-xyz"));
            let err = result.unwrap_err();
            assert!(
                matches!(err, CoreError::GoToolchainMissing { .. }),
                "expected GoToolchainMissing, got {err:?}"
            );
            // Display must render without panic and mention the toolchain.
            assert!(err.to_string().contains("Go toolchain"));
        }
    }

    /// The skew refusal names both toolchains, the selection that produced it, and a way out.
    ///
    /// A user reading this has a working `go`, a working project, and a pipeline that refuses to
    /// run; the message is the whole of what they get, so every fact needed to act on it has to
    /// be in the line itself.
    #[test]
    fn the_toolchain_skew_error_names_both_versions_and_a_remedy() {
        let error = CoreError::GoToolchainSkew {
            module_toolchain: "go1.27.0".to_string(),
            helper_toolchain: "go1.26.2".to_string(),
            selection: "local".to_string(),
            helper_path: "/tmp/gnr8-goextract/abc123/goextract".to_string(),
        };
        let text = error.to_string();
        assert!(text.contains("go1.27.0"), "{text}");
        assert!(text.contains("go1.26.2"), "{text}");
        assert!(text.contains("GOTOOLCHAIN is local"), "{text}");
        assert!(
            text.contains("/tmp/gnr8-goextract/abc123/goextract"),
            "the reader must be able to act without knowing the cache layout: {text}"
        );
    }

    mod run_pyextract {
        use super::{run_pyextract_with, CoreError};

        #[test]
        fn returns_python_toolchain_missing_when_binary_absent() {
            // A binary name that cannot exist on PATH forces the spawn to fail with an io::Error
            // -> PythonToolchainMissing, NOT a panic (T-02-02-py). Forced via the `_with` split so
            // we never mutate the process PATH.
            let result =
                run_pyextract_with("gnr8-nonexistent-python-binary-xyz", "/some/target/dir");
            let err = result.unwrap_err();
            assert!(
                matches!(err, CoreError::PythonToolchainMissing { .. }),
                "expected PythonToolchainMissing, got {err:?}"
            );
            // Display must render without panic and mention the toolchain.
            assert!(err.to_string().contains("Python toolchain"));
        }
    }

    mod goflags_normalization {
        use super::super::{
            absolutize_path, apply_helper_build_env, commit_verified_helper_in_dir, go_toolchain,
            go_toolchain_from_env, go_toolchain_with_command, goextract_build_command,
            goextract_dir, goextract_hashed_binary_name, goextract_identity, goextract_source_hash,
            normalize_goflags_for_identity, open_temp_goextract_dir, reclaim_stale_helper_temps,
            resolve_temp_dir, stage_verified_store_binary_in_locked_dir, temp_goextract_base,
            verify_cached_goextract_binary_in_dir, write_helper_binary_meta_in_dir,
            HelperBinaryMeta, GO_ENV_SETTINGS, GO_HELPER_DOWNLOAD_ENV_SETTINGS,
            HELPER_BINARY_META_FILE, HELPER_BINARY_META_VERSION,
        };
        #[cfg(unix)]
        use super::super::{
            goextract_binary, run_goextract_with_identity, HELPER_BINARY_LOCK_FILE,
        };
        use crate::manifest::blake3_file;
        use crate::store::Store;
        #[cfg(unix)]
        use crate::CoreError;

        fn set_executable(path: &std::path::Path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            #[cfg(not(unix))]
            {
                let _ = path;
            }
        }

        #[test]
        fn helper_binary_dir_persists_inside_store_and_falls_back_to_temp_dir() {
            let key = "a".repeat(64);
            let root =
                std::env::temp_dir().join(format!("gnr8-helper-store-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let store = Store::at(root.clone());

            let (stored, _dir) = store
                .open_helper_dir("goextract", &key)
                .expect("store helper dir");
            assert!(
                stored.starts_with(&root),
                "expected helper dir under store root, got {}",
                stored.display()
            );
            assert!(stored.is_dir());

            let (fallback, _local_dir) =
                open_temp_goextract_dir(&key).expect("temp fallback helper dir");
            let temp_base = temp_goextract_base().expect("temp base");
            assert!(
                fallback.starts_with(&temp_base),
                "expected fallback under {}, got {}",
                temp_base.display(),
                fallback.display()
            );

            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&fallback);
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn corrupted_symlinked_or_non_executable_helper_is_rejected_without_unlinking_live_file() {
            let key = "b".repeat(64);
            let root = std::env::temp_dir()
                .join(format!("gnr8-helper-corrupt-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let store = Store::at(root.clone());
            let (dir_path, dir) = store.open_helper_dir("goextract", &key).unwrap();
            let seed = root.join("seed-payload");
            std::fs::write(&seed, b"valid helper binary payload").unwrap();
            let (len, hash) = blake3_file(&seed).unwrap();
            let bin_name = goextract_hashed_binary_name(&hash);
            let bin = dir_path.join(&bin_name);
            let meta_path = dir_path.join(HELPER_BINARY_META_FILE);
            std::fs::write(&bin, b"valid helper binary payload").unwrap();
            set_executable(&bin);
            write_helper_binary_meta_in_dir(
                &dir,
                &HelperBinaryMeta {
                    version: HELPER_BINARY_META_VERSION,
                    cache_key: key.clone(),
                    binary_len: len,
                    binary_hash: hash.clone(),
                },
            )
            .unwrap();

            assert_eq!(
                verify_cached_goextract_binary_in_dir(&dir, &key),
                Some((bin_name.clone(), len, hash.clone()))
            );

            // Same-length 1-byte corruption is rejected without unlinking the file out from under
            // a concurrent reader.
            std::fs::write(&bin, b"valid helper binary payloaX").unwrap();
            set_executable(&bin);
            assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());
            assert!(bin.exists());

            // Truncated non-empty binary is rejected.
            std::fs::write(&bin, b"valid").unwrap();
            set_executable(&bin);
            write_helper_binary_meta_in_dir(
                &dir,
                &HelperBinaryMeta {
                    version: HELPER_BINARY_META_VERSION,
                    cache_key: key.clone(),
                    binary_len: len,
                    binary_hash: hash.clone(),
                },
            )
            .unwrap();
            assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());
            assert!(bin.exists());

            // Binary without metadata sidecar is rejected.
            let _ = std::fs::remove_file(&meta_path);
            std::fs::write(&bin, b"unverified").unwrap();
            set_executable(&bin);
            assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());

            // Restore valid entry, then verify Unix permission, symlink, and FIFO rejections.
            std::fs::write(&bin, b"valid helper binary payload").unwrap();
            set_executable(&bin);
            write_helper_binary_meta_in_dir(
                &dir,
                &HelperBinaryMeta {
                    version: HELPER_BINARY_META_VERSION,
                    cache_key: key.clone(),
                    binary_len: len,
                    binary_hash: hash.clone(),
                },
            )
            .unwrap();
            assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_some());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                // Non-executable (0600), owner-nonexecutable (0601), and group/world-writable
                // (0770 / 0777) binaries are all rejected.
                for bad_mode in [0o600, 0o601, 0o770, 0o777] {
                    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(bad_mode))
                        .unwrap();
                    assert!(
                        verify_cached_goextract_binary_in_dir(&dir, &key).is_none(),
                        "mode {bad_mode:04o} must be rejected"
                    );
                }
                set_executable(&bin);

                // Symlinked binary is rejected.
                let outside = root.join("outside-bin");
                std::fs::write(&outside, b"valid helper binary payload").unwrap();
                set_executable(&outside);
                let _ = std::fs::remove_file(&bin);
                std::os::unix::fs::symlink(&outside, &bin).unwrap();
                assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());

                // Planted FIFO at binary or metadata completes immediately without blocking.
                let _ = std::fs::remove_file(&bin);
                assert!(std::process::Command::new("mkfifo")
                    .arg(&bin)
                    .status()
                    .unwrap()
                    .success());
                assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());

                let _ = std::fs::remove_file(&meta_path);
                assert!(std::process::Command::new("mkfifo")
                    .arg(&meta_path)
                    .status()
                    .unwrap()
                    .success());
                assert!(verify_cached_goextract_binary_in_dir(&dir, &key).is_none());
            }

            // Content-addressed publication preserves a previously verified binary when a newer
            // build produces different bytes after metadata loss, and stale staging temps are
            // reclaimed without removing fresh ones.
            let key2 = "c".repeat(64);
            let (dir2_path, dir2) = store.open_helper_dir("goextract", &key2).unwrap();
            let tmp1 = dir2_path.join(".goextract.test1.tmp");
            std::fs::write(&tmp1, b"helper build one").unwrap();
            set_executable(&tmp1);
            let (l1, h1) = blake3_file(&tmp1).unwrap();
            let (pub1, len1, hash1) = commit_verified_helper_in_dir(
                &dir2,
                &dir2_path,
                ".goextract.test1.tmp",
                &key2,
                true,
            )
            .unwrap();
            assert_eq!((len1, hash1.as_str()), (l1, h1.as_str()));
            let tmp2 = dir2_path.join(".goextract.test2.tmp");
            std::fs::write(&tmp2, b"helper build two!!").unwrap();
            set_executable(&tmp2);
            let (l2, h2) = blake3_file(&tmp2).unwrap();
            let _ = std::fs::remove_file(dir2_path.join(HELPER_BINARY_META_FILE));
            let (pub2, len2, hash2) = commit_verified_helper_in_dir(
                &dir2,
                &dir2_path,
                ".goextract.test2.tmp",
                &key2,
                true,
            )
            .unwrap();
            assert_eq!((len2, hash2.as_str()), (l2, h2.as_str()));
            assert_ne!(pub1, pub2);
            assert_eq!(
                std::fs::read(dir2_path.join(&pub1)).unwrap(),
                b"helper build one",
                "live previously verified binary must not be overwritten by a different build"
            );
            assert_eq!(
                verify_cached_goextract_binary_in_dir(&dir2, &key2),
                Some((pub2, l2, h2))
            );

            let stale_tmp = dir2_path.join(".goextract.9999.0.tmp");
            let stale_umask_tmp = dir2_path.join(".goextract.9999.0.tmp-go-tmp-umask");
            let fresh_tmp = dir2_path.join(".goextract.9999.1.tmp");
            std::fs::write(&stale_tmp, b"abandoned").unwrap();
            std::fs::write(&stale_umask_tmp, b"abandoned-umask").unwrap();
            std::fs::write(&fresh_tmp, b"in-flight").unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
            for path in [&stale_tmp, &stale_umask_tmp] {
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
            reclaim_stale_helper_temps(&dir2);
            assert!(!stale_tmp.exists(), "stale helper temp must be reclaimed");
            assert!(
                !stale_umask_tmp.exists(),
                "stale Go umask staging temp must be reclaimed"
            );
            assert!(fresh_tmp.exists(), "fresh helper temp must be preserved");

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn strips_only_validated_positive_parallelism_flags() {
            assert_eq!(normalize_goflags_for_identity(""), "");
            assert_eq!(normalize_goflags_for_identity("-p=4"), "");
            assert_eq!(normalize_goflags_for_identity("--p=16"), "");
            assert_eq!(normalize_goflags_for_identity("'-p=4'"), "");
            assert_eq!(normalize_goflags_for_identity("\"-p=4\""), "");
            assert_eq!(
                normalize_goflags_for_identity("-p=1 -trimpath"),
                "-trimpath"
            );
            assert_eq!(
                normalize_goflags_for_identity("-trimpath -p=8"),
                "-trimpath"
            );
            // Quotes only count at field start: `-tags="foo"` is DISTINCT from `-tags=foo` and
            // `-p="4"` is NOT a valid integer flag.
            assert_ne!(
                normalize_goflags_for_identity(r#"-tags="foo""#),
                normalize_goflags_for_identity("-tags=foo")
            );
            assert_eq!(
                normalize_goflags_for_identity(r#"-tags="foo" -p=4"#),
                normalize_goflags_for_identity(r#"-tags="foo""#)
            );
            assert_eq!(normalize_goflags_for_identity(r#"-p="4""#), r#"-p="4""#);
            // Leading zeros (`08`, `010`), zero, negative, overflow, and non-flag tokens are
            // preserved verbatim so invalid GOFLAGS never alias valid ones.
            for preserved in [
                "-p=0",
                "-p=-1",
                "-p=08",
                "-p=010",
                "-p=999999999999999999999",
                "-p=4abc",
                "-p 4",
                "--p 4",
                "-p=0 -p=4",
                "-p=4 -p=0",
                "-p=0 -trimpath",
                "-trimpath foo",
                "-",
                "--",
                "---bad",
                "-=1",
                "--=1",
                "-trimpath\u{00a0}",
                "'-tags=unterminated -p=4",
            ] {
                assert_eq!(
                    normalize_goflags_for_identity(preserved),
                    preserved,
                    "GOFLAGS={preserved:?} must be preserved verbatim"
                );
            }
            // Quoted `-tags=a b` retains its exact value while stripping `-p=4`.
            assert_eq!(
                normalize_goflags_for_identity("'-tags=a b' -p=4"),
                "'-tags=a b'"
            );
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn differential_goflags_agrees_with_installed_go_toolchain() {
            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let dir =
                std::env::temp_dir().join(format!("gnr8-goflags-diff-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("go.mod"), "module example.com/gf\n\ngo 1.22\n").unwrap();
            std::fs::write(dir.join("a.go"), "package gf\n").unwrap();

            let go_accepts = |goflags: &str| -> bool {
                std::process::Command::new("go")
                    .args(["list", "."])
                    .env("GOENV", "off")
                    .env("GOWORK", "off")
                    .env("GOFLAGS", goflags)
                    .current_dir(&dir)
                    .output()
                    .expect("run go list")
                    .status
                    .success()
            };

            for invalid in ["-p=08", r#"-p="4""#, "-p=0", "-p=-1", "-p 4"] {
                assert!(
                    !go_accepts(invalid),
                    "expected installed go to reject GOFLAGS={invalid:?}"
                );
                assert_ne!(
                    normalize_goflags_for_identity(invalid),
                    "",
                    "rejected GOFLAGS={invalid:?} must never alias empty GOFLAGS"
                );
            }
            for valid in ["-p=4", "--p=4", "'-p=4'", "\"-p=4\""] {
                assert!(
                    go_accepts(valid),
                    "expected installed go to accept GOFLAGS={valid:?}"
                );
                assert_eq!(
                    normalize_goflags_for_identity(valid),
                    "",
                    "accepted GOFLAGS={valid:?} should normalize identically to empty"
                );
            }

            std::fs::write(
                dir.join("tagged.go"),
                "//go:build foo\n\npackage gf\n\nconst Tagged = true\n",
            )
            .unwrap();
            let list_files = |goflags: &str| -> String {
                let out = std::process::Command::new("go")
                    .args(["list", "-f", "{{.GoFiles}}", "."])
                    .env("GOENV", "off")
                    .env("GOWORK", "off")
                    .env("GOFLAGS", goflags)
                    .current_dir(&dir)
                    .output()
                    .expect("run go list");
                assert!(out.status.success());
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            assert_eq!(list_files("-tags=foo"), "[a.go tagged.go]");
            assert_eq!(list_files(r#"-tags="foo""#), "[a.go]");
            assert_ne!(
                normalize_goflags_for_identity("-tags=foo"),
                normalize_goflags_for_identity(r#"-tags="foo""#)
            );

            // Verify through the actual `go env -json` toolchain identity reader.
            let read_toolchain = |goflags: &str, goexperiment: &str| {
                let mut cmd = std::process::Command::new("go");
                cmd.arg("env")
                    .arg("-json")
                    .args(GO_ENV_SETTINGS)
                    .env("GOENV", "off")
                    .env("GOWORK", "off")
                    .env("GOFLAGS", goflags)
                    .env("GOEXPERIMENT", goexperiment)
                    .current_dir(&dir);
                go_toolchain_with_command(cmd).expect("read go toolchain via go env -json")
            };

            // `-p=0 -p=4` is accepted by Go while `-p=0` and `-p=4 -p=0` are rejected; all three
            // must remain distinct in toolchain identity.
            assert!(!go_accepts("-p=0"));
            assert!(go_accepts("-p=0 -p=4"));
            assert!(!go_accepts("-p=4 -p=0"));
            let tc_p0 = read_toolchain("-p=0", "");
            let tc_p0_p4 = read_toolchain("-p=0 -p=4", "");
            let tc_p4_p0 = read_toolchain("-p=4 -p=0", "");
            assert_ne!(tc_p0.identity, tc_p0_p4.identity);
            assert_ne!(tc_p0.identity, tc_p4_p0.identity);
            assert_ne!(tc_p0_p4.identity, tc_p4_p0.identity);

            // Trailing U+00A0 is rejected by Go and must survive `go env -json` without `.trim()`.
            assert!(go_accepts("-trimpath"));
            assert!(!go_accepts("-trimpath\u{00a0}"));
            let tc_trimpath = read_toolchain("-trimpath", "");
            let tc_trimpath_nbsp = read_toolchain("-trimpath\u{00a0}", "");
            assert_ne!(tc_trimpath.identity, tc_trimpath_nbsp.identity);

            // Newline-separated GOFLAGS parses through `go env -json` without line-count mismatch
            // and normalizes validated `-p=4`.
            assert!(go_accepts("-trimpath\n-p=4"));
            let tc_nl = read_toolchain("-trimpath\n-p=4", "");
            assert_eq!(tc_trimpath.identity, tc_nl.identity);

            // GOEXPERIMENT changes target extraction identity while leaving the isolated helper
            // binary build identity unchanged.
            let tc_plain = read_toolchain("", "");
            let tc_exp = read_toolchain("", "arenas");
            assert_ne!(tc_plain.identity, tc_exp.identity);
            assert_eq!(tc_plain.helper_identity, tc_exp.helper_identity);

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn toolchain_identity_matches_across_valid_parallelism_flags_but_not_semantic_flags() {
            let mk = |goflags: &str, goexp: &str, gofips: &str, go111: &str, goamd64: &str| {
                serde_json::json!({
                    "GOVERSION": "go1.27.0",
                    "GOOS": "linux",
                    "GOARCH": "amd64",
                    "GOHOSTOS": "linux",
                    "GOHOSTARCH": "amd64",
                    "GOFLAGS": goflags,
                    "GOEXPERIMENT": goexp,
                    "GOFIPS140": gofips,
                    "GO111MODULE": go111,
                    "CGO_ENABLED": "1",
                    "GOTOOLCHAIN": "auto",
                    "GO386": "",
                    "GOAMD64": goamd64,
                    "GOARM": "",
                    "GOARM64": "",
                    "GOMIPS": "",
                    "GOMIPS64": "",
                    "GOPPC64": "",
                    "GORISCV64": "",
                    "GOWASM": ""
                })
                .to_string()
            };
            let base = go_toolchain_from_env(&mk("", "", "off", "on", "v1")).unwrap();
            let with_p = go_toolchain_from_env(&mk("-p=4", "", "off", "on", "v1")).unwrap();
            let with_double_p =
                go_toolchain_from_env(&mk("--p=12", "", "off", "on", "v1")).unwrap();
            let with_trimpath =
                go_toolchain_from_env(&mk("-trimpath", "", "off", "on", "v1")).unwrap();
            let with_bad_p = go_toolchain_from_env(&mk("-p 4", "", "off", "on", "v1")).unwrap();
            let with_exp = go_toolchain_from_env(&mk("", "arenas", "off", "on", "v1")).unwrap();
            let with_fips = go_toolchain_from_env(&mk("", "", "latest", "on", "v1")).unwrap();
            let with_mod_off = go_toolchain_from_env(&mk("", "", "off", "off", "v1")).unwrap();
            let with_v3 = go_toolchain_from_env(&mk("", "", "off", "on", "v3")).unwrap();

            assert_eq!(base.identity, with_p.identity);
            assert_eq!(base.identity, with_double_p.identity);
            assert_ne!(base.identity, with_trimpath.identity);
            assert_ne!(base.identity, with_bad_p.identity);
            assert_ne!(base.identity, with_exp.identity);
            assert_ne!(base.identity, with_fips.identity);
            assert_ne!(base.identity, with_mod_off.identity);
            assert_ne!(base.identity, with_v3.identity);
            assert_eq!(base.helper_identity, with_exp.helper_identity);
            assert_eq!(base.helper_identity, with_fips.helper_identity);
            assert_eq!(base.helper_identity, with_mod_off.helper_identity);
            assert_eq!(base.helper_identity, with_v3.helper_identity);
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn helper_build_forwards_goenv_download_and_vcs_settings_while_isolating_host_build() {
            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let dir =
                std::env::temp_dir().join(format!("gnr8-go-env-proxy-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir temp dir");
            std::fs::write(
                dir.join("go.mod"),
                "module example.org/proxytest\n\ngo 1.22\n",
            )
            .expect("write go.mod");
            let env_file = dir.join("go.env");
            let fake_proxy = "https://corp-proxy.example.invalid,direct";
            let fake_modcache = dir.join("custom-gomodcache");
            let fake_gocache = dir.join("custom-gocache");
            std::fs::write(
                &env_file,
                format!(
                    "GOPROXY={fake_proxy}\nGOMODCACHE={}\nGOCACHE={}\nGONOPROXY=corp.example\nGOVCS=*:off\nCGO_ENABLED=1\nGOAMD64=v3\nGOFLAGS=-mod=mod\nGOEXPERIMENT=arenas\n",
                    fake_modcache.display(),
                    fake_gocache.display(),
                ),
            )
            .expect("write custom GOENV file");

            let mut probe = std::process::Command::new("go");
            probe
                .arg("env")
                .arg("-json")
                .args(GO_ENV_SETTINGS)
                .args(GO_HELPER_DOWNLOAD_ENV_SETTINGS)
                .arg("GOROOT")
                .arg("GOWORK")
                .env("GOENV", &env_file)
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
                .env_remove("GOVCS")
                .env_remove("CGO_ENABLED")
                .env_remove("GOAMD64")
                .env_remove("GOFLAGS")
                .env_remove("GOEXPERIMENT")
                .current_dir(&dir);
            let tc_with_proxy = go_toolchain_with_command(probe).expect("probe with GOENV");

            let mut probe_plain = std::process::Command::new("go");
            probe_plain
                .arg("env")
                .arg("-json")
                .args(GO_ENV_SETTINGS)
                .args(GO_HELPER_DOWNLOAD_ENV_SETTINGS)
                .arg("GOROOT")
                .arg("GOWORK")
                .env("GOENV", "off")
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
                .env_remove("GOVCS")
                .env_remove("CGO_ENABLED")
                .env_remove("GOAMD64")
                .env_remove("GOFLAGS")
                .env_remove("GOEXPERIMENT")
                .current_dir(&dir);
            let tc_plain = go_toolchain_with_command(probe_plain).expect("probe plain");

            // Download/cache/target-feature/cgo settings must NOT pollute helper_identity.
            assert_eq!(tc_with_proxy.helper_identity, tc_plain.helper_identity);
            assert!(
                !tc_with_proxy.goroot.is_empty(),
                "probed Go toolchain must capture GOROOT for stdlib exclusion"
            );
            assert!(
                !tc_with_proxy.gomodcache.is_empty(),
                "probed Go toolchain must capture GOMODCACHE for remote module cache exclusion"
            );

            // Applying helper build env under GOENV=off must preserve the user's GOPROXY,
            // GOMODCACHE, GOCACHE, GONOPROXY, and GOVCS from the env file while isolating
            // CGO_ENABLED=0, GO111MODULE=on, GOFIPS140=off, GO_EXTLINK_ENABLED="",
            // GOFLAGS/GOEXPERIMENT/GOWORK, and host OS/arch.
            let mut check = std::process::Command::new("go");
            check
                .args([
                    "env",
                    "-json",
                    "GOPROXY",
                    "GOMODCACHE",
                    "GOCACHE",
                    "GONOPROXY",
                    "GOVCS",
                    "CGO_ENABLED",
                    "GO111MODULE",
                    "GOFIPS140",
                    "GO_EXTLINK_ENABLED",
                    "GOFLAGS",
                    "GOEXPERIMENT",
                    "GOWORK",
                    "GOOS",
                    "GOARCH",
                ])
                .env("GOENV", &env_file)
                .env("GO111MODULE", "off")
                .env("GOFIPS140", "latest")
                .env("GO_EXTLINK_ENABLED", "1")
                .env("GOOS", "windows")
                .env("GOARCH", "arm64")
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
                .env_remove("GOVCS")
                .env_remove("CGO_ENABLED")
                .env_remove("GOFLAGS")
                .env_remove("GOEXPERIMENT")
                .current_dir(&dir);
            apply_helper_build_env(&mut check, &tc_with_proxy);
            let output = check.output().expect("run go env with helper build env");
            assert!(output.status.success());
            let parsed: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("parse go env json");
            assert_eq!(parsed["GOPROXY"].as_str(), Some(fake_proxy));
            assert_eq!(
                parsed["GOMODCACHE"].as_str(),
                Some(fake_modcache.to_string_lossy().as_ref())
            );
            assert_eq!(
                parsed["GOCACHE"].as_str(),
                Some(fake_gocache.to_string_lossy().as_ref())
            );
            assert_eq!(parsed["GONOPROXY"].as_str(), Some("corp.example"));
            assert_eq!(parsed["GOVCS"].as_str(), Some("*:off"));
            assert_eq!(parsed["CGO_ENABLED"].as_str(), Some("0"));
            assert_eq!(parsed["GO111MODULE"].as_str(), Some("on"));
            assert_eq!(parsed["GOFIPS140"].as_str(), Some("off"));
            assert_eq!(parsed["GO_EXTLINK_ENABLED"].as_str(), Some(""));
            assert_eq!(parsed["GOFLAGS"].as_str(), Some(""));
            assert_eq!(parsed["GOEXPERIMENT"].as_str(), Some(""));
            assert_eq!(parsed["GOWORK"].as_str(), Some("off"));
            assert_eq!(
                parsed["GOOS"].as_str(),
                Some(tc_with_proxy.host_os.as_str())
            );
            assert_eq!(
                parsed["GOARCH"].as_str(),
                Some(tc_with_proxy.host_arch.as_str())
            );

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn helper_build_succeeds_without_c_compiler_or_working_git() {
            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/goalservice");
            let toolchain = go_toolchain("go", fixture).expect("probe go toolchain");
            let root = goextract_dir().expect("goextract dir");
            let scratch = std::env::temp_dir().join(format!(
                "gnr8-helper-build-isolation-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&scratch);
            std::fs::create_dir_all(&scratch).unwrap();
            let out_bin = scratch.join(if cfg!(windows) {
                "goextract-isolated.exe"
            } else {
                "goextract-isolated"
            });

            let mut cmd = goextract_build_command("go", &root, &toolchain, &out_bin);
            // Force a nonexistent C compiler and a failing `git` ahead of PATH; the isolated
            // pure-Go `-buildvcs=false -trimpath` helper build must succeed and embed no VCS info.
            cmd.env("CC", scratch.join("nonexistent-cc"));
            #[cfg(unix)]
            {
                let fake_bin = scratch.join("fake-bin");
                std::fs::create_dir_all(&fake_bin).unwrap();
                let fake_git = fake_bin.join("git");
                std::fs::write(&fake_git, "#!/bin/sh\nexit 128\n").unwrap();
                set_executable(&fake_git);
                let existing_path = std::env::var_os("PATH").unwrap_or_default();
                let joined_path = std::env::join_paths(
                    std::iter::once(fake_bin).chain(std::env::split_paths(&existing_path)),
                )
                .unwrap();
                cmd.env("PATH", joined_path);
            }
            let output = cmd.output().expect("run isolated goextract build");
            assert!(
                output.status.success(),
                "isolated goextract build must succeed without C compiler or working git: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(out_bin.is_file());

            let meta = std::process::Command::new("go")
                .args(["version", "-m"])
                .arg(&out_bin)
                .output()
                .expect("inspect built helper metadata");
            assert!(meta.status.success());
            let meta_stdout = String::from_utf8_lossy(&meta.stdout);
            assert!(
                meta_stdout.contains("CGO_ENABLED=0"),
                "expected CGO_ENABLED=0 in build info:\n{meta_stdout}"
            );
            assert!(
                !meta_stdout.contains("vcs.revision"),
                "expected no vcs.revision with -buildvcs=false:\n{meta_stdout}"
            );

            // Ambient GO_EXTLINK_ENABLED=1 and compiler debug vars must be cleared by
            // `apply_helper_build_env`, producing a byte-identical binary without invoking CC.
            let polluted_bin = scratch.join(if cfg!(windows) {
                "goextract-polluted.exe"
            } else {
                "goextract-polluted"
            });
            let mut polluted_cmd = std::process::Command::new("go");
            polluted_cmd
                .args([
                    "build",
                    "-mod=readonly",
                    "-pgo=off",
                    "-buildvcs=false",
                    "-trimpath",
                    "-o",
                ])
                .arg(&polluted_bin)
                .arg(".")
                .current_dir(&root)
                .env("CC", scratch.join("nonexistent-cc"))
                .env("GO_EXTLINK_ENABLED", "1")
                .env("GOCOMPILEDEBUG", "checkptr=2")
                .env("GOSSAFUNC", "main")
                .env("GOSSADIR", &scratch)
                .env("GOCLOBBERDEADHASH", "0");
            apply_helper_build_env(&mut polluted_cmd, &toolchain);
            let polluted_out = polluted_cmd.output().expect("run polluted isolated build");
            assert!(
                polluted_out.status.success(),
                "isolated build must clear GO_EXTLINK_ENABLED and compiler debug vars: {}",
                String::from_utf8_lossy(&polluted_out.stderr)
            );
            assert_eq!(
                blake3_file(&out_bin).unwrap(),
                blake3_file(&polluted_bin).unwrap(),
                "ambient GO_EXTLINK_ENABLED/compiler-debug vars must not alter built helper bytes"
            );

            let _ = std::fs::remove_dir_all(&scratch);
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn helper_build_ignores_stray_vendor_and_pgo_while_hashing_asm_inputs() {
            struct DirCleanup(std::path::PathBuf);
            impl Drop for DirCleanup {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }

            fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
                std::fs::create_dir_all(dst).unwrap();
                for entry in std::fs::read_dir(src).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name();
                    if name == "vendor" || name == ".git" {
                        continue;
                    }
                    let src_path = entry.path();
                    let dst_path = dst.join(&name);
                    if src_path.is_dir() {
                        copy_tree(&src_path, &dst_path);
                    } else {
                        std::fs::copy(&src_path, &dst_path).unwrap();
                    }
                }
            }

            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/goalservice");
            let toolchain = go_toolchain("go", fixture).expect("probe go toolchain");
            let clean_root = goextract_dir().expect("goextract dir");
            let scratch =
                std::env::temp_dir().join(format!("gnr8-helper-vendor-pgo-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&scratch);
            let _cleanup = DirCleanup(scratch.clone());
            let copied_root = scratch.join("goextract-copy");
            copy_tree(&clean_root, &copied_root);

            let clean_hash = goextract_source_hash(&copied_root).unwrap();

            // 1. Adding assembly, header, syso, cgo, or swig compiler inputs must change
            //    `goextract_source_hash`.
            for (rel, content) in [
                ("extra.s", b"// comment-only asm\n".as_slice()),
                ("extra.h", b"/* asm header */\n".as_slice()),
                ("extra.syso", b"synthetic-obj".as_slice()),
                ("extra.swig", b"".as_slice()),
                ("extra.swigcxx", b"".as_slice()),
                ("extra.c", b"/* c file */\n".as_slice()),
            ] {
                let extra = copied_root.join(rel);
                std::fs::write(&extra, content).unwrap();
                assert_ne!(
                    goextract_source_hash(&copied_root).unwrap(),
                    clean_hash,
                    "adding compiler input {rel} must invalidate goextract_source_hash"
                );
                std::fs::remove_file(&extra).unwrap();
            }

            // 2. Plant a synthetic `vendor/` tree with broken Go source AND a malformed
            //    `default.pgo`: Go's default auto-vendoring and auto-PGO both fail on them, while
            //    `-mod=readonly -pgo=off` ignores both and produces a byte-identical binary.
            let go_mod = std::fs::read_to_string(copied_root.join("go.mod")).unwrap();
            let tools_ver = go_mod
                .lines()
                .find_map(|line| {
                    let trimmed = line.trim();
                    let rest = trimmed.strip_prefix("require ").unwrap_or(trimmed).trim();
                    rest.strip_prefix("golang.org/x/tools ").map(|ver| {
                        ver.split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_string()
                    })
                })
                .expect("goextract/go.mod requires golang.org/x/tools");
            let vendor_pkg = copied_root.join("vendor/golang.org/x/tools/go/packages");
            std::fs::create_dir_all(&vendor_pkg).unwrap();
            std::fs::write(
                copied_root.join("vendor/modules.txt"),
                format!("# golang.org/x/tools {tools_ver}\n## explicit; go 1.24\ngolang.org/x/tools/go/packages\n"),
            )
            .unwrap();
            std::fs::write(
                vendor_pkg.join("packages.go"),
                "package packages\nTHIS IS INVALID VENDORED GO SOURCE\n",
            )
            .unwrap();
            std::fs::write(copied_root.join("default.pgo"), b"not-a-valid-pgo-file").unwrap();
            assert_eq!(
                goextract_source_hash(&copied_root).unwrap(),
                clean_hash,
                "root vendor/ and default.pgo are disabled by -mod=readonly -pgo=off"
            );

            let bin_name = if cfg!(windows) { "out.exe" } else { "out" };
            let clean_bin = scratch.join(format!("clean-{bin_name}"));
            let isolated_bin = scratch.join(format!("isolated-{bin_name}"));
            let control_bin = scratch.join(format!("control-{bin_name}"));

            // Control A: without `-mod=readonly`, Go's automatic vendoring fails on broken vendor/.
            let mut auto_vendor_cmd = std::process::Command::new("go");
            auto_vendor_cmd
                .args(["build", "-pgo=off", "-buildvcs=false", "-trimpath", "-o"])
                .arg(&control_bin)
                .arg(".")
                .current_dir(&copied_root);
            apply_helper_build_env(&mut auto_vendor_cmd, &toolchain);
            assert!(
                !auto_vendor_cmd.output().unwrap().status.success(),
                "control build without -mod=readonly should have selected broken vendor/"
            );

            // Control B: without `-pgo=off`, Go's automatic PGO fails on invalid default.pgo.
            let mut auto_pgo_cmd = std::process::Command::new("go");
            auto_pgo_cmd
                .args([
                    "build",
                    "-mod=readonly",
                    "-buildvcs=false",
                    "-trimpath",
                    "-o",
                ])
                .arg(&control_bin)
                .arg(".")
                .current_dir(&copied_root);
            apply_helper_build_env(&mut auto_pgo_cmd, &toolchain);
            assert!(
                !auto_pgo_cmd.output().unwrap().status.success(),
                "control build without -pgo=off should have rejected invalid default.pgo"
            );

            let out_clean = goextract_build_command("go", &clean_root, &toolchain, &clean_bin)
                .output()
                .expect("build clean goextract");
            assert!(
                out_clean.status.success(),
                "clean build failed: {}",
                String::from_utf8_lossy(&out_clean.stderr)
            );
            let out_isolated =
                goextract_build_command("go", &copied_root, &toolchain, &isolated_bin)
                    .output()
                    .expect("build isolated goextract");
            assert!(
                out_isolated.status.success(),
                "isolated build must ignore vendor/ and default.pgo via -mod=readonly -pgo=off: {}",
                String::from_utf8_lossy(&out_isolated.stderr)
            );

            assert_eq!(
                blake3_file(&clean_bin).unwrap(),
                blake3_file(&isolated_bin).unwrap(),
                "-mod=readonly -pgo=off must produce a byte-identical binary"
            );
        }

        #[test]
        fn stage_verified_store_binary_enforces_mode_and_rejects_corrupted_source() {
            let root =
                std::env::temp_dir().join(format!("gnr8-helper-stage-pin-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let store_path = root.join("store-leaf");
            let local_path = root.join("local-leaf");
            std::fs::create_dir_all(&store_path).unwrap();
            std::fs::create_dir_all(&local_path).unwrap();
            let store_dir =
                cap_std::fs::Dir::open_ambient_dir(&store_path, cap_std::ambient_authority())
                    .unwrap();
            let local_dir =
                cap_std::fs::Dir::open_ambient_dir(&local_path, cap_std::ambient_authority())
                    .unwrap();

            let key = "d".repeat(64);
            let seed = root.join("seed");
            std::fs::write(&seed, b"verified store helper bytes").unwrap();
            let (len, hash) = blake3_file(&seed).unwrap();
            let bin_name = goextract_hashed_binary_name(&hash);
            std::fs::write(store_path.join(&bin_name), b"verified store helper bytes").unwrap();

            // 1. Happy path stages exact bytes with 0500 mode on Unix.
            let staged = stage_verified_store_binary_in_locked_dir(
                &store_dir,
                &local_path,
                &local_dir,
                &key,
                &bin_name,
                len,
                &hash,
            )
            .expect("staging valid store binary must succeed");
            assert_eq!(staged, absolutize_path(local_path.join(&bin_name)).unwrap());
            assert_eq!(
                std::fs::read(&staged).unwrap(),
                b"verified store helper bytes"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o500, "staged binary must be 0500, got {mode:04o}");
            }

            // 2. Modified source bytes failing digest verification are rejected with no leftover
            //    staged binary or temp files in a clean local dir.
            let corrupt_dest_path = root.join("local-leaf-corrupt");
            std::fs::create_dir_all(&corrupt_dest_path).unwrap();
            let corrupt_dest_dir = cap_std::fs::Dir::open_ambient_dir(
                &corrupt_dest_path,
                cap_std::ambient_authority(),
            )
            .unwrap();
            std::fs::write(store_path.join(&bin_name), b"verified store helper byteX").unwrap();
            let err = stage_verified_store_binary_in_locked_dir(
                &store_dir,
                &corrupt_dest_path,
                &corrupt_dest_dir,
                &key,
                &bin_name,
                len,
                &hash,
            )
            .expect_err("corrupted store binary must fail integrity verification");
            assert!(
                err.to_string().contains("integrity verification"),
                "expected integrity error, got: {err}"
            );
            assert!(
                std::fs::read_dir(&corrupt_dest_path)
                    .unwrap()
                    .next()
                    .is_none(),
                "failed staging must leave no files in local dir"
            );

            // 3. Copy I/O error (e.g. source replaced by a directory) reports a staging I/O error
            //    distinct from integrity verification.
            let _ = std::fs::remove_file(store_path.join(&bin_name));
            std::fs::create_dir(store_path.join(&bin_name)).unwrap();
            let io_err = stage_verified_store_binary_in_locked_dir(
                &store_dir,
                &corrupt_dest_path,
                &corrupt_dest_dir,
                &key,
                &bin_name,
                len,
                &hash,
            )
            .expect_err("directory source must report staging I/O error");
            let io_text = io_err.to_string();
            assert!(
                io_text.contains("failed to stage local goextract helper")
                    || io_text.contains("failed to open cached store helper"),
                "expected staging I/O error, got: {io_text}"
            );
            assert!(
                !io_text.contains("integrity verification"),
                "copy I/O error must not masquerade as integrity failure: {io_text}"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn resolve_temp_dir_handles_parent_traversal_and_missing_leaf_safely() {
            let root =
                std::env::temp_dir().join(format!("gnr8-resolve-tmp-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let sub_a = root.join("a");
            let existing_tmp = root.join("tmp");
            std::fs::create_dir_all(&sub_a).unwrap();
            std::fs::create_dir_all(&existing_tmp).unwrap();
            let canonical_existing = std::fs::canonicalize(&existing_tmp).unwrap();

            // Existing TMPDIR containing `..` resolves physically without tripping Store's
            // parent-directory traversal rejection.
            let with_dotdot = sub_a.join("..").join("tmp");
            let resolved_existing = resolve_temp_dir(&with_dotdot).unwrap();
            assert_eq!(resolved_existing, canonical_existing);

            // Non-existing leaf beneath an existing `a/..` prefix also resolves cleanly.
            let missing_leaf = sub_a.join("..").join("fresh-tmp");
            let resolved_missing = resolve_temp_dir(&missing_leaf).unwrap();
            assert_eq!(
                resolved_missing,
                std::fs::canonicalize(&root).unwrap().join("fresh-tmp")
            );

            let bad = root.join("does-not-exist").join("..").join("tmp");
            #[cfg(unix)]
            {
                // POSIX rejects traversing `..` through a non-existing directory.
                assert!(resolve_temp_dir(&bad).is_err());
            }
            #[cfg(windows)]
            {
                // Win32 collapses `does-not-exist\..\tmp` lexically before opening the target.
                assert_eq!(resolve_temp_dir(&bad).unwrap(), canonical_existing);
            }

            let _ = std::fs::remove_dir_all(&root);
        }

        #[cfg(unix)]
        #[test]
        fn non_executable_store_helper_stages_verified_local_copy_and_preserves_identity() {
            use std::os::unix::fs::PermissionsExt as _;

            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/goalservice");
            let root =
                std::env::temp_dir().join(format!("gnr8-helper-noexec-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let store = Store::at(root.join("store"));
            let identity = goextract_identity(fixture, Some(&store)).expect("build store helper");
            assert!(identity.binary.starts_with(store.root()));
            assert!(identity.store_dir.is_some());

            // Simulate a `noexec` / Landlock execution denial on the Store binary (readable `0400`,
            // non-executable so `execve` returns EACCES / PermissionDenied).
            std::fs::set_permissions(&identity.binary, std::fs::Permissions::from_mode(0o400))
                .unwrap();
            let expected_hash = identity.binary_hash.clone();
            let facts = run_goextract_with_identity(&identity, fixture, &[], &[])
                .expect("PermissionDenied on Store helper must stage verified copy to local temp");
            assert!(!facts.facts.routes.is_empty());
            assert_eq!(identity.binary_hash, expected_hash);

            let _ =
                std::fs::set_permissions(&identity.binary, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&root);
        }

        #[cfg(unix)]
        #[test]
        fn compiler_failure_is_not_retried_while_store_output_failure_falls_back() {
            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/goalservice");
            let toolchain = go_toolchain("go", fixture).expect("probe go toolchain");
            let root =
                std::env::temp_dir().join(format!("gnr8-helper-fail-mode-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();

            // 1. A genuine compiler/dependency failure (stderr does not reference the Store
            //    staging file) must fail immediately after ONE build attempt with its exact stderr.
            let count_file = root.join("calls.log");
            let failing_go = root.join("fake-go-dep-fail.sh");
            std::fs::write(
                &failing_go,
                format!(
                    "#!/bin/sh\necho x >> '{}'\necho 'module lookup disabled by GOPROXY=off' >&2\nexit 1\n",
                    count_file.display()
                ),
            )
            .unwrap();
            set_executable(&failing_go);
            let store = Store::at(root.join("store-dep-fail"));
            let err = goextract_binary(&failing_go.to_string_lossy(), &toolchain, Some(&store))
                .err()
                .expect("genuine build failure must return HelperExit");
            assert!(
                matches!(
                    &err,
                    CoreError::HelperExit { stderr, .. }
                        if stderr.contains("module lookup disabled by GOPROXY=off")
                ),
                "expected HelperExit with original compiler diagnostic, got {err:?}"
            );
            let calls = std::fs::read_to_string(&count_file).unwrap();
            assert_eq!(
                calls.lines().count(),
                1,
                "genuine compiler failure must not be retried"
            );

            // 2. A staging-output write failure mentioning the Store `-o` path (e.g. ENOSPC) must
            //    fall back to the local temp cache and succeed.
            let store_full_root = root.join("store-full");
            let enospc_go = root.join("fake-go-enospc.sh");
            std::fs::write(
                &enospc_go,
                format!(
                    "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then out=\"$arg\"; fi\n  prev=\"$arg\"\ndone\ncase \"$out\" in\n  '{}'/*) echo \"copying a.out to $out: no space left on device\" >&2; exit 1 ;;\nesac\nexec go \"$@\"\n",
                    store_full_root.display()
                ),
            )
            .unwrap();
            set_executable(&enospc_go);
            let store_full = Store::at(store_full_root);
            let resolved =
                goextract_binary(&enospc_go.to_string_lossy(), &toolchain, Some(&store_full))
                    .expect("Store staging ENOSPC must fall back to local temp dir");
            let temp_base = temp_goextract_base().expect("temp base");
            assert!(
                resolved.path.starts_with(&temp_base),
                "expected fallback in {}, got {}",
                temp_base.display(),
                resolved.path.display()
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn concurrent_store_helper_builds_and_unwritable_store_cases_behave_cleanly() {
            struct CleanupGuard {
                root: std::path::PathBuf,
                #[cfg(unix)]
                chmod_dirs: Vec<std::path::PathBuf>,
            }
            impl Drop for CleanupGuard {
                fn drop(&mut self) {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        for dir in &self.chmod_dirs {
                            let _ = std::fs::set_permissions(
                                dir,
                                std::fs::Permissions::from_mode(0o700),
                            );
                        }
                    }
                    let _ = std::fs::remove_dir_all(&self.root);
                }
            }

            if std::process::Command::new("go")
                .arg("version")
                .output()
                .is_err()
            {
                return;
            }
            let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/goalservice");
            let root =
                std::env::temp_dir().join(format!("gnr8-helper-concurrent-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut guard = CleanupGuard {
                root: root.clone(),
                #[cfg(unix)]
                chmod_dirs: Vec::new(),
            };
            let store_root = root.join("store");

            // Relative paths passed through `absolutize_path` resolve against cwd so relative
            // `Store::at("rel-store")` helper paths execute cleanly even after `current_dir`
            // switches to `goextract_dir()`.
            let rel = std::path::PathBuf::from("rel-store/helpers/goextract/aa/bb/goextract-cc");
            let abs = absolutize_path(rel.clone()).expect("absolutize relative helper path");
            assert!(abs.is_absolute());
            assert_eq!(abs, std::env::current_dir().unwrap().join(&rel));

            // Two concurrent cold builds into the same Store must serialize cleanly and return
            // identical verified content-addressed binary paths and hashes.
            let sr1 = store_root.clone();
            let sr2 = store_root.clone();
            let h1 = std::thread::spawn(move || {
                let store = Store::at(sr1);
                goextract_identity(fixture, Some(&store))
            });
            let h2 = std::thread::spawn(move || {
                let store = Store::at(sr2);
                goextract_identity(fixture, Some(&store))
            });
            let id1 = h1.join().unwrap().expect("first helper build");
            let id2 = h2.join().unwrap().expect("second helper build");
            assert!(id1.binary.is_absolute());
            assert!(id1.binary.starts_with(&store_root));
            assert_eq!(id1.binary, id2.binary);
            assert_eq!(id1.binary_hash, id2.binary_hash);

            // Deleting the Store helper binary (the `GoToolchainSkew` remedy) forces a rebuild in
            // the Store without resurrecting stale bytes from `$TMPDIR`.
            std::fs::remove_file(&id1.binary).unwrap();
            let store = Store::at(store_root.clone());
            let rebuilt = goextract_identity(fixture, Some(&store))
                .expect("deleting Store helper must force a clean rebuild");
            assert!(rebuilt.binary.starts_with(&store_root));
            assert!(rebuilt.binary.is_file());

            let temp_base = temp_goextract_base().expect("temp base");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                let leaf_dir = id1.binary.parent().unwrap().to_path_buf();
                guard.chmod_dirs.push(leaf_dir.clone());

                // 1. Pre-populated read-only Store still hits without writing.
                std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let ro_hit = goextract_identity(fixture, Some(&store))
                    .expect("pre-populated read-only store must still hit");
                assert_eq!(ro_hit.binary, id1.binary);
                assert_eq!(ro_hit.binary_hash, id1.binary_hash);
                std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o700))
                    .unwrap();

                // 2. Read-only leaf dir (0500) retaining a writable `.build.lock` and missing
                //    metadata must be treated as a cache miss (falling back to temp dir), never
                //    failing generation.
                let _ = std::fs::remove_file(leaf_dir.join(HELPER_BINARY_META_FILE));
                assert!(leaf_dir.join(HELPER_BINARY_LOCK_FILE).is_file());
                std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let ro_miss = goextract_identity(fixture, Some(&store))
                    .expect("0500 store leaf with writable lock must fall back to local temp dir");
                assert!(
                    ro_miss.binary.starts_with(&temp_base),
                    "expected fallback in temp dir {}, got {}",
                    temp_base.display(),
                    ro_miss.binary.display()
                );
                assert_eq!(ro_miss.binary_hash, id1.binary_hash);
                std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o700))
                    .unwrap();

                // 3. A directory occupying the content-addressed binary path in the Store must
                //    also be treated as a cache miss rather than aborting generation.
                let _ = std::fs::remove_file(&id1.binary);
                std::fs::create_dir(&id1.binary).unwrap();
                let obstructed = goextract_identity(fixture, Some(&store))
                    .expect("obstructed store binary target must fall back to local temp dir");
                assert!(
                    obstructed.binary.starts_with(&temp_base),
                    "expected fallback in temp dir {}, got {}",
                    temp_base.display(),
                    obstructed.binary.display()
                );
                let _ = std::fs::remove_dir(&id1.binary);

                // 3b. A directory occupying `goextract.meta.json` in the Store prevents valid
                //     metadata publication (`require_meta_write = true`) and must fall back cleanly
                //     to the local temp dir.
                let _ = std::fs::remove_file(&id1.binary);
                let meta_path = leaf_dir.join(HELPER_BINARY_META_FILE);
                let _ = std::fs::remove_file(&meta_path);
                std::fs::create_dir(&meta_path).unwrap();
                let obstructed_meta = goextract_identity(fixture, Some(&store))
                    .expect("obstructed store metadata must fall back to local temp dir");
                assert!(
                    obstructed_meta.binary.starts_with(&temp_base),
                    "expected fallback in temp dir {}, got {}",
                    temp_base.display(),
                    obstructed_meta.binary.display()
                );
                let _ = std::fs::remove_dir(&meta_path);

                // 4. Read-only empty Store root falls back cleanly to local temp dir.
                let ro_empty_root = root.join("ro-empty-store");
                std::fs::create_dir_all(&ro_empty_root).unwrap();
                guard.chmod_dirs.push(ro_empty_root.clone());
                std::fs::set_permissions(&ro_empty_root, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let ro_empty = Store::at(ro_empty_root);
                let fallback = goextract_identity(fixture, Some(&ro_empty))
                    .expect("unwritable store must fall back to local temp dir");
                assert!(
                    fallback.binary.starts_with(&temp_base),
                    "expected fallback in temp dir {}, got {}",
                    temp_base.display(),
                    fallback.binary.display()
                );
            }
            let _ = (&guard, &temp_base);
        }

        #[test]
        fn build_goextract_invocation_passes_goroot_gomodcache_and_loaded_modules() {
            let cmd = super::super::build_goextract_invocation(
                std::path::Path::new("/bin/goextract"),
                "/work/svc",
                "/usr/local/go",
                "/cache/gomod",
                &["./routes/...".to_string()],
                &["./schemas/...".to_string()],
            );
            let args: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                args,
                vec![
                    "/work/svc",
                    "--compact",
                    "--include-loaded-modules",
                    "--goroot",
                    "/usr/local/go",
                    "--gomodcache",
                    "/cache/gomod",
                    "--route-package",
                    "./routes/...",
                    "--schema-package",
                    "./schemas/...",
                ]
            );
        }

        #[test]
        fn goflags_declines_source_cache_detects_external_flags_and_malformed_quotes() {
            use super::super::goflags_declines_source_cache;

            assert!(!goflags_declines_source_cache(""));
            assert!(!goflags_declines_source_cache("-mod=readonly -p=4"));
            assert!(!goflags_declines_source_cache("-tags=overlay"));
            assert!(goflags_declines_source_cache("-overlay=/tmp/o.json"));
            assert!(goflags_declines_source_cache("--overlay=/tmp/o.json"));
            assert!(goflags_declines_source_cache(
                "-p=4 '-overlay=/tmp/with space/o.json'"
            ));
            assert!(goflags_declines_source_cache("-overlay /tmp/o.json"));
            assert!(goflags_declines_source_cache("-modfile=../alt.mod"));
            assert!(goflags_declines_source_cache("--modfile ../alt.mod"));
            assert!(goflags_declines_source_cache("-toolexec=/bin/wrap"));
            assert!(goflags_declines_source_cache("-C=/tmp/other"));
            assert!(goflags_declines_source_cache("-C /tmp/other"));
            assert!(goflags_declines_source_cache("'-overlay=/unterminated"));

            // Also verify `GoExtractWire` parses host-private closure metadata without adding
            // required fields to the public `gnr8::facts::GoFacts` struct literal.
            let public_literal = gnr8::facts::GoFacts {
                module: "example.org/p".to_string(),
                extractor_toolchain: "go1.26.2".to_string(),
                routes: Vec::new(),
                schemas: Vec::new(),
                diagnostics: Vec::new(),
            };
            assert_eq!(public_literal.module, "example.org/p");

            let wire_json = r#"{
                "module": "example.org/p",
                "extractor_toolchain": "go1.26.2",
                "loaded_modules": ["example.org/p"],
                "loaded_package_dirs": ["/work/p"],
                "loaded_package_paths": ["example.org/p"],
                "routes": [],
                "schemas": [],
                "diagnostics": []
            }"#;
            let decoded: super::super::GoExtractOutput =
                serde_json::from_str::<super::super::GoExtractWire>(wire_json)
                    .expect("decode GoExtractWire")
                    .into();
            assert_eq!(decoded.facts.module, "example.org/p");
            assert_eq!(decoded.loaded_modules, vec!["example.org/p"]);
            assert_eq!(decoded.loaded_package_dirs, vec!["/work/p"]);
            assert_eq!(decoded.loaded_package_paths, vec!["example.org/p"]);
            assert!(
                serde_json::from_str::<super::super::GoExtractWire>(
                    r#"{"module":"x","routes":[],"schemas":[],"diagnostics":[],"unexpected":1}"#,
                )
                .is_err(),
                "GoExtractWire must retain deny_unknown_fields"
            );

            // Also confirm `go_toolchain_from_env` wires `GOFLAGS` into `has_uncacheable_goflags`.
            let overlay_json = r#"{
                "GOVERSION": "go1.26.2",
                "GOOS": "linux",
                "GOARCH": "amd64",
                "GOHOSTOS": "linux",
                "GOHOSTARCH": "amd64",
                "GOTOOLCHAIN": "auto",
                "GOFLAGS": "-overlay=/tmp/overlay.json",
                "GOEXPERIMENT": "",
                "GOFIPS140": "",
                "GO111MODULE": "on",
                "CGO_ENABLED": "1",
                "GO386": "sse2",
                "GOAMD64": "v1",
                "GOARM": "7",
                "GOARM64": "v8.0",
                "GOMIPS": "hardfloat",
                "GOMIPS64": "hardfloat",
                "GOPPC64": "power8",
                "GORISCV64": "rva20u64",
                "GOWASM": "",
                "GOROOT": "/usr/local/go",
                "GOMODCACHE": "/home/user/go/pkg/mod",
                "GOWORK": ""
            }"#;
            let tc_overlay = go_toolchain_from_env(overlay_json).expect("parse overlay env");
            assert!(tc_overlay.has_uncacheable_goflags);

            let clean_json = overlay_json.replace("-overlay=/tmp/overlay.json", "-mod=readonly");
            let tc_clean = go_toolchain_from_env(&clean_json).expect("parse clean env");
            assert!(!tc_clean.has_uncacheable_goflags);
        }

        #[test]
        fn goenv_pin_isolates_relative_goenv_and_detects_concurrent_edits() {
            let _iso = super::super::test_isolate_ambient_cgo_env();
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-pin-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize scratch root");
            let target_str = root.to_str().expect("utf8 scratch dir");
            std::fs::write(
                root.join("go.mod"),
                "module example.org/goenvtest\n\ngo 1.22\n",
            )
            .expect("write go.mod");
            std::fs::write(root.join("app.go"), "package app\n").expect("write app.go");

            // Relative GOENV must resolve against `target_dir`, not the process working dir.
            assert_eq!(
                super::super::snapshot_goenv_file(std::ffi::OsStr::new("off"), target_str),
                super::super::GoEnvSnapshot::Off
            );
            assert_eq!(
                super::super::snapshot_goenv_file(std::ffi::OsStr::new("missing.env"), target_str),
                super::super::GoEnvSnapshot::Off
            );
            let rel_env = root.join("rel.env");
            std::fs::write(&rel_env, b"GOFLAGS=-tags=first\n").expect("write rel.env");
            let snap =
                super::super::snapshot_goenv_file(std::ffi::OsStr::new("rel.env"), target_str);
            assert_eq!(
                snap,
                super::super::GoEnvSnapshot::Bytes(b"GOFLAGS=-tags=first\n".to_vec())
            );

            // TempGoEnvPin pins `go env` to the captured bytes even after `rel.env` mutates.
            let pin = super::super::TempGoEnvPin::from_snapshot(&snap);
            assert!(pin.is_pinned());
            std::fs::write(&rel_env, b"GOFLAGS=-tags=second\n").expect("mutate rel.env");
            let mut cmd = std::process::Command::new("go");
            cmd.args(["env", "-json", "GOFLAGS"])
                .current_dir(&root)
                .env_remove("GOFLAGS");
            pin.apply(&mut cmd);
            let out = cmd.output().expect("run go env with pin");
            assert!(out.status.success());
            let parsed: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("parse go env json");
            assert_eq!(
                parsed.get("GOFLAGS").and_then(serde_json::Value::as_str),
                Some("-tags=first"),
                "pinned GOENV must ignore edits to the original GOENV file"
            );
            drop(pin);

            // End-to-end bracket check through `run_goextract_with_identity`:
            // build the toolchain identity under `tracked.env` so ambient GOENV settings cannot
            // cause a mismatch, then verify intact vs mutated vs unbounded snapshots.
            let mut identity =
                super::super::goextract_identity(target_str, None).expect("identity");
            let tracked_env = root.join("tracked.env");
            std::fs::write(&tracked_env, b"# snapshot v1\n").expect("write tracked.env");
            let tracked_os = tracked_env.as_os_str().to_os_string();
            let tracked_snap = super::super::snapshot_goenv_file(&tracked_os, target_str);
            let tracked_pin = super::super::TempGoEnvPin::from_snapshot(&tracked_snap);
            identity.toolchain =
                super::super::go_toolchain_with_pin("go", target_str, Some(&tracked_pin))
                    .expect("toolchain under tracked.env");
            identity.toolchain.goenv = tracked_os;
            identity.toolchain.goenv_snapshot = tracked_snap;
            drop(tracked_pin);

            let ok_run = super::super::run_goextract_with_identity(&identity, target_str, &[], &[])
                .expect("extract with intact goenv");
            assert!(
                ok_run.env_bracket_valid,
                "unchanged GOENV snapshot must validate the extraction env bracket"
            );

            std::fs::write(&tracked_env, b"# snapshot v2\n").expect("edit tracked.env");
            let mutated_run =
                super::super::run_goextract_with_identity(&identity, target_str, &[], &[])
                    .expect("extract after goenv mutation");
            assert!(
                !mutated_run.env_bracket_valid,
                "concurrent GOENV file mutation must invalidate the extraction env bracket"
            );

            identity.toolchain.goenv_snapshot = super::super::GoEnvSnapshot::Unbounded;
            let unbounded_run =
                super::super::run_goextract_with_identity(&identity, target_str, &[], &[])
                    .expect("extract with unbounded goenv");
            assert!(
                !unbounded_run.env_bracket_valid,
                "unbounded GOENV snapshot must decline caching"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn write_private_temp_goenv_resolves_relative_tmpdir_to_absolute_path() {
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-reltmp-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let rel_tmp_dir = root.join("rel-tmp");
            std::fs::create_dir_all(&rel_tmp_dir).expect("mkdir rel-tmp");
            let canon_rel_tmp_dir =
                std::fs::canonicalize(&rel_tmp_dir).expect("canonicalize rel-tmp");
            let cwd = std::env::current_dir().expect("cwd");
            let rel_tmp = {
                let cwd_comps: Vec<_> = cwd.components().collect();
                let dst_comps: Vec<_> = canon_rel_tmp_dir.components().collect();
                if cwd_comps.first() == dst_comps.first() {
                    let common = cwd_comps
                        .iter()
                        .zip(dst_comps.iter())
                        .take_while(|(a, b)| a == b)
                        .count();
                    let mut rel = std::path::PathBuf::new();
                    for _ in common..cwd_comps.len() {
                        rel.push("..");
                    }
                    for comp in &dst_comps[common..] {
                        rel.push(comp.as_os_str());
                    }
                    assert!(
                        !rel.is_absolute(),
                        "constructed relative temp path must be relative: {rel:?}"
                    );
                    rel
                } else {
                    rel_tmp_dir.clone()
                }
            };
            let abs_pin_path =
                super::super::write_private_temp_goenv_in(&rel_tmp, b"GOFLAGS=-tags=reltmp\n")
                    .expect("write temp goenv under relative dir");
            assert!(
                abs_pin_path.is_absolute(),
                "temp GOENV pin path must be absolute even for relative TMPDIR: {abs_pin_path:?}"
            );
            let _ = std::fs::remove_file(&abs_pin_path);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn cgo_env_guard_declines_custom_flags_including_via_goenv() {
            let base_json = r#"{
                "GOVERSION": "go1.26.2",
                "GOOS": "linux",
                "GOARCH": "amd64",
                "GOHOSTOS": "linux",
                "GOHOSTARCH": "amd64",
                "GOTOOLCHAIN": "auto",
                "GOFLAGS": "",
                "GOEXPERIMENT": "",
                "GOFIPS140": "",
                "GO111MODULE": "on",
                "CGO_ENABLED": "1",
                "GO386": "sse2",
                "GOAMD64": "v1",
                "GOARM": "7",
                "GOARM64": "v8.0",
                "GOMIPS": "hardfloat",
                "GOMIPS64": "hardfloat",
                "GOPPC64": "power8",
                "GORISCV64": "rva20u64",
                "GOWASM": "",
                "CC": "gcc",
                "CXX": "g++",
                "AR": "ar",
                "GCCGO": "gccgo",
                "CGO_CFLAGS": "-O2 -g",
                "CGO_CPPFLAGS": "",
                "CGO_CXXFLAGS": "-O2 -g",
                "CGO_FFLAGS": "-O2 -g",
                "CGO_LDFLAGS": "-O2 -g",
                "PKG_CONFIG": "pkg-config"
            }"#;
            assert!(
                !go_toolchain_from_env(base_json)
                    .unwrap()
                    .has_uncacheable_cgo_env
            );
            let darwin_default = base_json
                .replace("\"GOOS\": \"linux\"", "\"GOOS\": \"darwin\"")
                .replace("\"CC\": \"gcc\"", "\"CC\": \"clang\"")
                .replace("\"CXX\": \"g++\"", "\"CXX\": \"clang++\"");
            assert!(
                !go_toolchain_from_env(&darwin_default)
                    .unwrap()
                    .has_uncacheable_cgo_env
            );

            for mutated in [
                base_json.replace("\"-O2 -g\"", "\"-include /tmp/ext/config.h\""),
                base_json.replace("\"CC\": \"gcc\"", "\"CC\": \"gcc -include /tmp/h.h\""),
                base_json.replace("\"CC\": \"gcc\"", "\"CC\": \"/tmp/wrapper-cc\""),
                base_json.replace("\"CXX\": \"g++\"", "\"CXX\": \"g++ -include /tmp/h.h\""),
                base_json.replace("\"AR\": \"ar\"", "\"AR\": \"/tmp/custom-ar\""),
                base_json.replace("\"GCCGO\": \"gccgo\"", "\"GCCGO\": \"/tmp/custom-gccgo\""),
            ] {
                assert!(
                    go_toolchain_from_env(&mutated)
                        .unwrap()
                        .has_uncacheable_cgo_env,
                    "custom compiler/cgo config must decline source caching"
                );
            }
            let cgo_off = base_json
                .replace("\"CC\": \"gcc\"", "\"CC\": \"gcc -include /tmp/h.h\"")
                .replace("\"CGO_ENABLED\": \"1\"", "\"CGO_ENABLED\": \"0\"");
            assert!(
                !go_toolchain_from_env(&cgo_off)
                    .unwrap()
                    .has_uncacheable_cgo_env
            );
        }

        #[test]
        fn cgo_env_guard_live_go_env_detects_env_and_goenv_overrides() {
            let _iso = super::super::test_isolate_ambient_cgo_env();
            let root = std::env::temp_dir().join(format!(
                "gnr8-cgo-goenv-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            let target_str = root.to_str().expect("utf8 root");
            std::fs::write(
                root.join("go.mod"),
                "module example.org/cgoguard\n\ngo 1.22\n",
            )
            .expect("write go.mod");

            for goenv_bytes in [
                b"CGO_ENABLED=1\nCGO_CFLAGS=-include /tmp/header.h\n".as_slice(),
                b"CGO_ENABLED=1\nCC=gcc -include /tmp/header.h\n".as_slice(),
            ] {
                let pin = super::super::TempGoEnvPin::from_snapshot(
                    &super::super::GoEnvSnapshot::Bytes(goenv_bytes.to_vec()),
                );
                let tc = super::super::go_toolchain_with_pin("go", target_str, Some(&pin))
                    .expect("probe toolchain with custom GOENV");
                assert!(
                    tc.has_uncacheable_cgo_env,
                    "GOENV custom cgo/CC must decline caching"
                );
            }

            let mut env_cc_cmd = std::process::Command::new("go");
            env_cc_cmd
                .arg("env")
                .arg("-json")
                .args(super::super::GO_ENV_SETTINGS)
                .args(super::super::GO_CGO_NONCOSTLY_GUARD_SETTINGS)
                .args(["GOROOT", "GOWORK", "GOMOD", "GOENV"])
                .env("GOENV", "off")
                .env("CGO_ENABLED", "1")
                .env("CC", "gcc -include /tmp/header.h")
                .current_dir(&root);
            let tc_env_cc = go_toolchain_with_command(env_cc_cmd).expect("env CC probe");
            assert!(
                tc_env_cc.has_uncacheable_cgo_env,
                "process env CC with compiler flags must decline caching"
            );

            // With `CGO_ENABLED=0`, malformed `CGO_CFLAGS` must NOT fail toolchain probing
            // because costly cgo flags are never evaluated when cgo is disabled.
            let pin_cgo0_malformed =
                super::super::TempGoEnvPin::from_snapshot(&super::super::GoEnvSnapshot::Bytes(
                    b"CGO_ENABLED=0\nCGO_CFLAGS='-include\n".to_vec(),
                ));
            let tc_cgo0 =
                super::super::go_toolchain_with_pin("go", target_str, Some(&pin_cgo0_malformed))
                    .expect("CGO_ENABLED=0 must ignore malformed CGO_CFLAGS");
            assert!(
                !tc_cgo0.has_uncacheable_cgo_env,
                "CGO_ENABLED=0 must stay cacheable despite malformed CGO_CFLAGS"
            );

            // With `CGO_ENABLED=1`, malformed `CGO_CFLAGS` must fail closed to uncacheable rather
            // than aborting toolchain probing.
            let pin_cgo1_malformed =
                super::super::TempGoEnvPin::from_snapshot(&super::super::GoEnvSnapshot::Bytes(
                    b"CGO_ENABLED=1\nCGO_CFLAGS='-include\n".to_vec(),
                ));
            let tc_cgo1 =
                super::super::go_toolchain_with_pin("go", target_str, Some(&pin_cgo1_malformed))
                    .expect("CGO_ENABLED=1 malformed CGO_CFLAGS must not crash probe");
            assert!(
                tc_cgo1.has_uncacheable_cgo_env,
                "CGO_ENABLED=1 malformed CGO_CFLAGS must decline caching"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(unix)]
        fn cgo_tools_on_path_rejects_wrappers_and_accepts_system_compiler() {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let root = std::env::temp_dir().join(format!(
                "gnr8-cc-path-guard-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let fake_bin = root.join("bin");
            std::fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");
            let target_os = if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(target_os = "freebsd") {
                "freebsd"
            } else {
                "linux"
            };
            let cc_name = super::super::go_default_cc(target_os);
            let sys_path = std::env::var_os("PATH").unwrap_or_default();
            let joined = |dir: &std::path::Path| {
                let mut entries = vec![dir.to_path_buf()];
                entries.extend(std::env::split_paths(&sys_path));
                std::env::join_paths(entries).expect("join PATH")
            };

            // 1. Shell-script wrapper named `gcc`/`clang` on PATH must decline caching.
            let wrapper = fake_bin.join(cc_name);
            std::fs::write(&wrapper, "#!/bin/sh\nexec /usr/bin/true \"$@\"\n")
                .expect("write wrapper");
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod wrapper");
            assert!(
                super::super::cgo_tools_on_path_decline_cache(target_os, Some(&joined(&fake_bin))),
                "shell wrapper named {cc_name} on PATH must decline caching"
            );

            // 2. Non-executable decoy in fake_bin must be skipped like exec.LookPath.
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o644))
                .expect("chmod non-exec");
            let real_host_declines =
                super::super::cgo_tools_on_path_decline_cache(target_os, Some(&sys_path));
            assert_eq!(
                super::super::cgo_tools_on_path_decline_cache(target_os, Some(&joined(&fake_bin))),
                real_host_declines,
                "non-executable file on PATH must be skipped like exec.LookPath"
            );
            let _ = std::fs::remove_file(&wrapper);

            // 3. Relative PATH entry preceding the system compiler must decline caching, while a
            // trailing empty entry after the verified system compiler remains allowed.
            let rel_first = std::env::join_paths(
                std::iter::once(std::path::PathBuf::from("rel-bin"))
                    .chain(std::env::split_paths(&sys_path)),
            )
            .expect("join rel PATH");
            assert!(
                super::super::cgo_tools_on_path_decline_cache(target_os, Some(&rel_first)),
                "relative PATH entry preceding {cc_name} must decline caching"
            );

            // 4. Symlink wrapper or copied native binary inside user temp dir must also decline.
            if let super::super::PathLookup::Found(real_cc) =
                super::super::find_executable_on_path(cc_name, &sys_path)
            {
                let canon_real = std::fs::canonicalize(&real_cc).expect("canon real cc");
                symlink(&canon_real, &wrapper).expect("symlink wrapper");
                assert!(
                    super::super::cgo_tools_on_path_decline_cache(
                        target_os,
                        Some(&joined(&fake_bin))
                    ),
                    "symlinked {cc_name} in temp dir on PATH must decline caching"
                );
                let _ = std::fs::remove_file(&wrapper);

                std::fs::copy(&canon_real, &wrapper).expect("copy native binary");
                std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod native copy");
                assert!(
                    super::super::cgo_tools_on_path_decline_cache(
                        target_os,
                        Some(&joined(&fake_bin))
                    ),
                    "native ELF/Mach-O wrapper binary in temp dir on PATH must decline caching"
                );
                let _ = std::fs::remove_file(&wrapper);
            }

            // 5. Wrapper for default CXX on PATH must also decline caching.
            let cxx_name = super::super::go_default_cxx(target_os);
            let fake_cxx = fake_bin.join(cxx_name);
            std::fs::write(&fake_cxx, "#!/bin/sh\nexec /usr/bin/true \"$@\"\n")
                .expect("write fake cxx");
            std::fs::set_permissions(&fake_cxx, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake cxx");
            assert!(
                super::super::cgo_tools_on_path_decline_cache(target_os, Some(&joined(&fake_bin))),
                "{cxx_name} wrapper on PATH must decline caching"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn gomod_probe_detects_tmpdir_at_module_root() {
            let root = std::env::temp_dir().join(format!(
                "gnr8-gomod-tmpdir-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            std::fs::write(
                root.join("go.mod"),
                "module example.org/tmproot\n\ngo 1.22\n",
            )
            .expect("write go.mod");
            let expected_gomod =
                std::fs::canonicalize(root.join("go.mod")).expect("canonical go.mod");

            let mut normal_cmd = std::process::Command::new("go");
            normal_cmd
                .arg("env")
                .arg("-json")
                .args(super::super::GO_ENV_SETTINGS)
                .args(["GOROOT", "GOWORK", "GOMOD", "GOENV"])
                .env("GOENV", "off")
                .current_dir(&root);
            let tc_normal = go_toolchain_with_command(normal_cmd).expect("normal GOMOD probe");
            assert_eq!(
                tc_normal
                    .gomod
                    .as_deref()
                    .and_then(|p| std::fs::canonicalize(p).ok()),
                Some(expected_gomod.clone()),
                "normal GOMOD probe must resolve to the module's go.mod"
            );

            let mut tmp_mod_cmd = std::process::Command::new("go");
            tmp_mod_cmd
                .arg("env")
                .arg("-json")
                .args(super::super::GO_ENV_SETTINGS)
                .args(["GOROOT", "GOWORK", "GOMOD", "GOENV"])
                .env("GOENV", "off")
                .env("TMPDIR", &root)
                .env("TMP", &root)
                .env("TEMP", &root)
                .current_dir(&root);
            let tc_tmp = go_toolchain_with_command(tmp_mod_cmd).expect("TMPDIR=root probe");
            assert_ne!(
                tc_tmp
                    .gomod
                    .as_deref()
                    .and_then(|p| std::fs::canonicalize(p).ok()),
                Some(expected_gomod),
                "TMPDIR equal to module root must suppress GOMOD selection"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(unix)]
        fn go_toolchain_atomic_goenv_probe_rejects_split_state_transition() {
            use std::os::unix::fs::PermissionsExt;

            let _iso = super::super::test_isolate_ambient_cgo_env();
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-split-race-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            std::fs::write(root.join("go.mod"), "module example.org/split\n\ngo 1.22\n")
                .expect("write go.mod");

            let goenv_path = root.join("go.env");
            let goenv_next = root.join("go.env.next");
            let marker = root.join("swapped");
            std::fs::write(
                &goenv_path,
                "CGO_ENABLED=1\nCGO_CFLAGS=-include /tmp/unused/config.h\n",
            )
            .expect("write initial goenv");
            std::fs::write(
                &goenv_next,
                "CGO_ENABLED=1\nCC=gcc -include /tmp/unused/config.h\n",
            )
            .expect("write next goenv");

            let sys_path = std::env::var_os("PATH").unwrap_or_default();
            let real_go = match super::super::find_executable_on_path("go", &sys_path) {
                super::super::PathLookup::Found(path) => path,
                other => {
                    assert_eq!(
                        other,
                        super::super::PathLookup::Found(std::path::PathBuf::new()),
                        "go binary not found on PATH"
                    );
                    return;
                }
            };
            let go_wrapper = root.join("go-wrapper");
            std::fs::write(
                &go_wrapper,
                format!(
                    "#!/bin/sh\n'{}' \"$@\"\nrc=$?\nif [ ! -f '{}' ]; then\n  : > '{}'\n  mv '{}' '{}'\nfi\nexit $rc\n",
                    real_go.display(),
                    marker.display(),
                    marker.display(),
                    goenv_next.display(),
                    goenv_path.display()
                ),
            )
            .expect("write go wrapper");
            std::fs::set_permissions(&go_wrapper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod go wrapper");

            let _override = super::super::test_override_go_env(vec![(
                "GOENV".to_string(),
                goenv_path.into_os_string(),
            )]);
            let tc = super::super::go_toolchain(
                go_wrapper.to_str().expect("utf8 wrapper"),
                root.to_str().expect("utf8 root"),
            )
            .expect("atomic go_toolchain probe");
            assert!(
                tc.has_uncacheable_cgo_env,
                "swapping GOENV from CGO_CFLAGS to CC between probes must never produce a cacheable hybrid"
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(unix)]
        fn go_toolchain_atomic_goenv_probe_covers_cgo0_to_preview_and_cgo1_transitions() {
            use std::os::unix::fs::PermissionsExt;

            let _iso = super::super::test_isolate_ambient_cgo_env();
            let Some(real_go) = super::super::test_find_executable_on_path("go") else {
                return;
            };
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-cgo0-swap-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            std::fs::write(
                root.join("go.mod"),
                "module example.org/cgo0swap\n\ngo 1.22\n",
            )
            .expect("write go.mod");

            let run_case = |label: &str, swap_after_call: u32, init_env: &str, next_env: &str| {
                let dir = root.join(label);
                std::fs::create_dir_all(&dir).expect("mkdir case");
                let (goenv_path, goenv_next, count_file, wrapper) = (
                    dir.join("go.env"),
                    dir.join("go.env.next"),
                    dir.join("count"),
                    dir.join("go-wrapper"),
                );
                std::fs::write(&goenv_path, init_env).expect("write init goenv");
                std::fs::write(&goenv_next, next_env).expect("write next goenv");
                let script = format!(
                    "#!/bin/sh\n'{}' \"$@\"\nrc=$?\nn=0; [ -f '{}' ] && n=$(cat '{}'); n=$((n+1)); printf '%s' \"$n\" > '{}'\nif [ \"$n\" -eq {} ] && [ -f '{}' ]; then mv '{}' '{}'; fi\nexit $rc\n",
                    real_go.display(),
                    count_file.display(),
                    count_file.display(),
                    count_file.display(),
                    swap_after_call,
                    goenv_next.display(),
                    goenv_next.display(),
                    goenv_path.display(),
                );
                std::fs::write(&wrapper, script).expect("write wrapper");
                std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod wrapper");
                let _ov = super::super::test_override_go_env(vec![
                    ("GOENV".to_string(), goenv_path.into_os_string()),
                    ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ]);
                super::super::go_toolchain(
                    wrapper.to_str().expect("utf8 wrapper"),
                    root.to_str().expect("utf8 root"),
                )
                .expect("probe toolchain")
            };

            let tc_preview = run_case(
                "preview",
                1,
                "CGO_ENABLED=0\n",
                "CGO_ENABLED=0\nGOFLAGS=-tags=preview\n",
            );
            assert!(
                tc_preview
                    .identity
                    .lines()
                    .any(|l| l == "GOFLAGS=\"-tags=preview\""),
                "pinned probe must observe post-discovery GOFLAGS=-tags=preview: {}",
                tc_preview.identity
            );

            let tc_cgo1 = run_case(
                "cgo1",
                1,
                "CGO_ENABLED=0\n",
                "CGO_ENABLED=1\nCGO_CFLAGS=-include /tmp/unused/config.h\n",
            );
            assert!(tc_cgo1.identity.lines().any(|l| l == "CGO_ENABLED=\"1\""));
            assert!(tc_cgo1.has_uncacheable_cgo_env);

            let tc_late = run_case(
                "late",
                2,
                "CGO_ENABLED=0\n",
                "CGO_ENABLED=0\nGOFLAGS=-tags=preview\n",
            );
            assert!(tc_late.has_uncacheable_cgo_env);

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(all(unix, not(target_os = "macos")))]
        fn probe_goenv_path_preserves_non_utf8_bytes_on_unix() {
            use std::os::unix::ffi::OsStrExt;

            let _iso = super::super::test_isolate_ambient_cgo_env();
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-nonutf8-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            let app = root.join("app");
            std::fs::create_dir_all(&app).expect("mkdir app");
            std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
                .expect("write go.mod");

            let non_utf8_env = root.join(std::ffi::OsStr::from_bytes(b"go-\xff.env"));
            let body = b"CGO_ENABLED=0\nGOFLAGS=-tags=preview\n";
            std::fs::write(&non_utf8_env, body).expect("write non-utf8 goenv");

            let _ov = super::super::test_override_go_env(vec![
                ("GOENV".to_string(), non_utf8_env.as_os_str().to_os_string()),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let app_str = app.to_str().expect("utf8 app");
            let tc = super::super::go_toolchain("go", app_str).expect("probe non-utf8 goenv");
            assert_eq!(
                tc.goenv.as_os_str().as_bytes(),
                non_utf8_env.as_os_str().as_bytes(),
                "GOENV discovery must preserve raw non-UTF-8 bytes"
            );
            assert_eq!(
                tc.goenv_snapshot,
                super::super::GoEnvSnapshot::Bytes(body.to_vec()),
                "non-UTF-8 GOENV file must be snapshotted faithfully rather than treated as Off"
            );
            assert!(
                tc.identity
                    .lines()
                    .any(|line| line == "GOFLAGS=\"-tags=preview\""),
                "pinned non-UTF-8 GOENV must propagate GOFLAGS=-tags=preview: {}",
                tc.identity
            );

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn probe_goenv_and_toolchain_ignore_goflags_env_formatting_flags() {
            let _iso = super::super::test_isolate_ambient_cgo_env();
            let root = std::env::temp_dir().join(format!(
                "gnr8-goenv-goflags-fmt-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let app = root.join("app");
            std::fs::create_dir_all(&app).expect("mkdir app");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            let app = root.join("app");
            std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
                .expect("write go.mod");
            let app_str = app.to_str().expect("utf8 app");
            let goenv_path = root.join("review.env");

            for flags in [
                "-changed -tags=preview",
                "-json -tags=preview",
                "-changed -json -u -w -tags=preview",
            ] {
                let body = format!("CGO_ENABLED=0\nGOFLAGS={flags}\n");
                std::fs::write(&goenv_path, body.as_bytes()).expect("write review.env");
                let _ov = super::super::test_override_go_env(vec![
                    ("GOENV".to_string(), goenv_path.as_os_str().to_os_string()),
                    ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ]);
                let tc = super::super::go_toolchain("go", app_str)
                    .expect("probe toolchain with go env flags in GOFLAGS");
                assert_eq!(
                    tc.goenv_snapshot,
                    super::super::GoEnvSnapshot::Bytes(body.into_bytes()),
                    "GOFLAGS={flags:?} must not corrupt GOENV discovery into Off"
                );
                assert!(
                    tc.identity
                        .lines()
                        .any(|line| line == format!("GOFLAGS={flags:?}")),
                    "toolchain identity must retain GOFLAGS={flags:?}: {}",
                    tc.identity
                );
            }

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(unix)]
        fn lexical_clean_path_and_uncleaned_path_lookup_detect_wrappers() {
            use std::os::unix::fs::{symlink, PermissionsExt};

            assert_eq!(
                super::super::lexical_clean_path(std::path::Path::new("/tmp/a/missing/..")),
                std::path::PathBuf::from("/tmp/a")
            );
            assert_eq!(
                super::super::lexical_clean_path(std::path::Path::new("/../../../usr//bin/./")),
                std::path::PathBuf::from("/usr/bin")
            );

            let root = std::env::temp_dir().join(format!(
                "gnr8-clean-path-cc-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let cc_bin = root.join("cc-bin");
            let target = root.join("other/nested");
            std::fs::create_dir_all(&cc_bin).expect("mkdir cc-bin");
            std::fs::create_dir_all(&target).expect("mkdir target");
            let root = std::fs::canonicalize(&root).expect("canonicalize root");
            let cc_bin = root.join("cc-bin");
            let link_dir = cc_bin.join("link");
            symlink(root.join("other/nested"), &link_dir).expect("symlink link");

            let target_os = if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(target_os = "freebsd") {
                "freebsd"
            } else {
                "linux"
            };
            let cc_name = super::super::go_default_cc(target_os);
            let wrapper = cc_bin.join(cc_name);
            std::fs::write(&wrapper, "#!/bin/sh\nexec /usr/bin/true \"$@\"\n")
                .expect("write wrapper");
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod wrapper");

            let sys_path = std::env::var_os("PATH").unwrap_or_default();
            for entry in [cc_bin.join("missing/.."), link_dir.join("..")] {
                let joined = std::env::join_paths(
                    std::iter::once(entry).chain(std::env::split_paths(&sys_path)),
                )
                .expect("join PATH");
                assert!(
                    super::super::cgo_tools_on_path_decline_cache(target_os, Some(&joined)),
                    "uncleaned PATH entry reaching {cc_name} wrapper must decline caching"
                );
            }

            // A `0o001` file owned by a non-root user satisfies Go's `mode & 0o111 != 0` check
            // (so `exec.LookPath` selects it and fails with EACCES) while `execve` skips it.
            // Verify `go_executable_on_path_is_ambiguous` treats it as ambiguous.
            if rustix::process::geteuid().as_raw() != 0 {
                let no_owner_exec_dir = root.join("no-owner-exec");
                std::fs::create_dir_all(&no_owner_exec_dir).expect("mkdir no-owner-exec");
                let bad_go = no_owner_exec_dir.join("go");
                std::fs::write(&bad_go, "#!/bin/sh\nexit 0\n").expect("write bad go");
                std::fs::set_permissions(&bad_go, std::fs::Permissions::from_mode(0o001))
                    .expect("chmod 0o001");
                let joined = std::env::join_paths(
                    std::iter::once(no_owner_exec_dir).chain(std::env::split_paths(&sys_path)),
                )
                .expect("join PATH");
                assert!(
                    super::super::verified_go_executable_digest(
                        "go",
                        Some(&joined),
                        "/usr/local/go",
                    )
                    .is_none(),
                    "mode-0o001 go entry must be treated as unverified between LookPath and execve"
                );
                let _ = std::fs::set_permissions(&bad_go, std::fs::Permissions::from_mode(0o600));
            }

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn ambient_c_compiler_env_guard_covers_gcc_compare_debug_and_clang_configs() {
            let _iso = super::super::test_isolate_ambient_cgo_env();
            for (var, val) in [
                ("GCC_COMPARE_DEBUG", "-include/tmp/unused/config.h"),
                ("CLANG_CONFIG_PATH", "/tmp/unused/clang.cfg"),
                ("CCC_OVERRIDE_OPTIONS", "+-include /tmp/unused/config.h"),
                ("CPATH", "/tmp/unused"),
                ("DEVELOPER_DIR", "/tmp/fake-xcode"),
            ] {
                let _ov = super::super::test_override_go_env(vec![(
                    var.to_string(),
                    std::ffi::OsString::from(val),
                )]);
                assert!(
                    super::super::ambient_c_compiler_env_declines_cache("1"),
                    "{var} must decline caching when cgo is enabled"
                );
                assert!(
                    !super::super::ambient_c_compiler_env_declines_cache("0"),
                    "{var} must be ignored when cgo is disabled"
                );
            }
        }

        #[test]
        #[cfg(not(unix))]
        fn cgo_tools_on_path_declines_without_verified_compiler_provenance() {
            assert!(
                super::super::cgo_tools_on_path_decline_cache(
                    "windows",
                    std::env::var_os("PATH").as_deref()
                ),
                "non-Unix targets must decline cgo caching without verified compiler provenance"
            );
        }

        #[test]
        fn r29_cross_unix_fifo_guard_parsers_match_freebsd_and_macos_formats() {
            // FreeBSD `ps -aHxo pid=,ppid=,wchan=`
            let (fb_ppid, fb_wchan) = super::super::parse_freebsd_ps_output(
                "  100     1 wait\n  200   100 fifoor\n  201   200 fifoow\n  202   100 select\n",
            );
            assert_eq!(fb_ppid.get(&200), Some(&100));
            assert_eq!(fb_ppid.get(&201), Some(&200));
            assert!(fb_wchan.contains(&200));
            assert!(fb_wchan.contains(&201));
            assert!(!fb_wchan.contains(&202));

            // FreeBSD `procstat -h -f`: both real `f -` and vnode `v f` formats, spaces & non-UTF-8
            // in COMM, plus truncated 8/9-token fixtures that must never panic.
            let mut procstat_line =
                b"  200 bad \xff comm   3 f - r-------   1       0 -   /var/tmp/blocked.go\n"
                    .to_vec();
            procstat_line.extend_from_slice(
                b"  201 cat           4 v f rw------   1       0 -   /var/tmp/vnode fifo.go\n",
            );
            procstat_line
                .extend_from_slice(b"  200 cat           1 p - rw------   2       0 -   -\n");
            procstat_line.extend_from_slice(b"  202 cat 3 f - r------- 1 0 -\n");
            procstat_line.extend_from_slice(b"  203 cat 3 f - r------- 1 0\n");
            let fb_fifos = super::super::parse_freebsd_procstat_named_fifos(&procstat_line);
            assert_eq!(
                fb_fifos,
                vec![
                    (
                        200,
                        3,
                        b"r-------".to_vec(),
                        b"/var/tmp/blocked.go".to_vec()
                    ),
                    (
                        201,
                        4,
                        b"rw------".to_vec(),
                        b"/var/tmp/vnode fifo.go".to_vec()
                    ),
                ]
            );

            // FreeBSD `fstat` pipe pairs (including access mode for write-end verification)
            let fb_pipes = super::super::parse_freebsd_fstat_pipe_pairs(
                "simon gnr8 100 5* pipe fffff80001 <-> fffff80002 0 r\n\
                 simon orphan 300 1* pipe fffff80002 <-> fffff80001 0 rw\n",
            );
            assert_eq!(
                fb_pipes,
                vec![
                    (
                        100,
                        5,
                        "fffff80001".to_string(),
                        "fffff80002".to_string(),
                        "r".to_string()
                    ),
                    (
                        300,
                        1,
                        "fffff80002".to_string(),
                        "fffff80001".to_string(),
                        "rw".to_string()
                    ),
                ]
            );

            // macOS `ps -axo pid=,ppid=,cputime=`
            let (mac_ppid, mac_cpu) =
                super::super::parse_macos_ps_output("  100     1 0:00.01\n  200   100 0:00.00\n");
            assert_eq!(mac_ppid.get(&200), Some(&100));
            assert_eq!(mac_cpu.get(&200).map(String::as_str), Some("0:00.00"));

            // macOS `lsof -n -P -F pftdain`
            let lsof_raw =
                b"p200\nf3\nar\ntFIFO\nd0x100\ni42\nn/var/tmp/blocked.go\nf1\naw\ntPIPE\nd0xabc\nn->0xdef\n";
            let recs = super::super::parse_macos_lsof_records(lsof_raw);
            assert_eq!(recs.len(), 2);
            assert_eq!(recs[0].pid, 200);
            assert_eq!(recs[0].fd, 3);
            assert_eq!(recs[0].access, b"r");
            assert_eq!(recs[0].file_type, b"FIFO");
            assert_eq!(recs[0].inode, Some(42));
            assert_eq!(recs[0].name, b"/var/tmp/blocked.go");
            assert_eq!(recs[1].file_type, b"PIPE");
            assert_eq!(recs[1].name, b"->0xdef");

            // macOS `sample` output
            assert!(super::super::macos_sample_indicates_blocking_open(
                "    +   892 __open  (in libsystem_kernel.dylib) + 10\n"
            ));
            assert!(!super::super::macos_sample_indicates_blocking_open(
                "    +   892 kevent  (in libsystem_kernel.dylib) + 10\n\
                 +     5 __open  (in libsystem_kernel.dylib) + 10\n"
            ));
        }

        #[test]
        #[cfg(target_os = "linux")]
        #[allow(clippy::too_many_lines)]
        fn r29_linux_fifo_guard_handles_non_utf8_comm_idle_writer_no_wchan_orphan_and_helper_hash()
        {
            use std::os::unix::ffi::OsStringExt as _;
            use std::os::unix::fs::PermissionsExt as _;

            // 1. Raw-byte `/proc/<pid>/stat` parser handles non-UTF-8 `comm` with `)` and spaces.
            assert_eq!(
                super::super::parse_linux_stat_state_and_ppid(
                    b"4242 (driv\xff ) name) S 1001 1001 1001\n"
                ),
                Some((b'S', 1001))
            );

            let root = std::env::temp_dir().join(format!(
                "gnr8-r29-linux-guard-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canon root");
            let fifo = root.join("blocked.go");
            let st = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(st.success());

            // 2. Non-UTF-8 child executable `driv\xff` blocked on FIFO is killed (no leak).
            let mut bad_name = root.as_os_str().to_os_string().into_vec();
            bad_name.extend_from_slice(b"/driv\xff");
            let bad_bin = std::path::PathBuf::from(std::ffi::OsString::from_vec(bad_name));
            let pid_file = root.join("driv.pid");
            std::fs::write(
                &bad_bin,
                format!(
                    "#!/bin/sh\necho $$ > \"{}\"\nexec /bin/cat \"{}\"\n",
                    pid_file.display(),
                    fifo.display()
                ),
            )
            .expect("write driv");
            std::fs::set_permissions(&bad_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod driv");
            let mut parent_cmd = std::process::Command::new("/bin/sh");
            parent_cmd.args(["-c", "\"$1\""]).arg("--").arg(&bad_bin);
            let err = super::super::run_command_with_fifo_guard(parent_cmd)
                .expect_err("non-UTF-8 descendant blocking on FIFO must fail");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");
            if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
                if let Ok(driv_pid) = pid_str.trim().parse::<u32>() {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    assert!(
                        !std::path::Path::new(&format!("/proc/{driv_pid}")).exists()
                            || super::super::linux_proc_state_and_ppid(driv_pid)
                                .is_some_and(|(s, _)| s == b'Z'),
                        "non-UTF-8 descendant PID {driv_pid} must not survive teardown"
                    );
                }
            }

            // 3. Wrapper that backgrounds a FIFO reader holding stdout and exits 0 must NOT hang
            //    joining pipe drains and must terminate the orphan.
            let orphan_pid_file = root.join("orphan.pid");
            let mut orphan_cmd = std::process::Command::new("/bin/sh");
            orphan_cmd.arg("-c").arg(format!(
                "/bin/cat \"{}\" &\necho $! > \"{}\"\nexit 0\n",
                fifo.display(),
                orphan_pid_file.display()
            ));
            let err = super::super::run_command_with_fifo_guard(orphan_cmd)
                .expect_err("reparented pipe-holding FIFO orphan must fail cleanly");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");
            if let Ok(pid_str) = std::fs::read_to_string(&orphan_pid_file) {
                if let Ok(orphan_pid) = pid_str.trim().parse::<u32>() {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    assert!(
                        !std::path::Path::new(&format!("/proc/{orphan_pid}")).exists()
                            || super::super::linux_proc_state_and_ppid(orphan_pid)
                                .is_some_and(|(s, _)| s == b'Z'),
                        "reparented pipe-holding orphan PID {orphan_pid} must not survive teardown"
                    );
                }
            }

            // 4. Blocking FIFO open detected even when `/proc/.../wchan` is disabled/unreadable.
            let mut no_wchan_cmd = std::process::Command::new("/bin/cat");
            no_wchan_cmd.arg(&fifo);
            let err = super::super::run_command_with_linux_fifo_guard_inner(no_wchan_cmd, false)
                .expect_err("blocking openat must be rejected even without wchan");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");

            // 5. Idle writer (`O_RDWR`) on FIFO causes immediate open and blocked read -> detected
            //    via open named FIFO fd in `/proc/<pid>/fd/*`.
            let idle_writer = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo)
                .expect("open fifo O_RDWR");
            let mut idle_cmd = std::process::Command::new("/bin/cat");
            idle_cmd.arg(&fifo);
            let err = super::super::run_command_with_fifo_guard(idle_cmd)
                .expect_err("idle-writer FIFO must be rejected");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");

            // 6. `goextract_source_hash` rejects a FIFO `blocked.go` inside the helper dir
            //    without hanging (both with and without an idle writer).
            let helper_dir = root.join("fake-goextract");
            std::fs::create_dir_all(&helper_dir).expect("mkdir fake-goextract");
            std::fs::write(
                helper_dir.join("go.mod"),
                "module example.org/h\n\ngo 1.22\n",
            )
            .expect("write go.mod");
            let helper_fifo = helper_dir.join("blocked.go");
            let st2 = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(&helper_fifo)
                .status()
                .expect("mkfifo helper");
            assert!(st2.success());
            let err = super::super::goextract_source_hash(&helper_dir)
                .expect_err("FIFO in helper dir must return CoreError::Config");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");
            let helper_writer = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&helper_fifo)
                .expect("open helper fifo O_RDWR");
            let err = super::super::goextract_source_hash(&helper_dir)
                .expect_err("idle-writer FIFO in helper dir must return CoreError::Config");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");

            drop(helper_writer);
            drop(idle_writer);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        #[cfg(target_os = "linux")]
        #[allow(clippy::too_many_lines)]
        fn r30_linux_fifo_guard_write_end_ownership_reparented_no_wchan_and_low_poll_cpu() {
            use std::os::fd::AsRawFd;

            let root = std::env::temp_dir().join(format!(
                "gnr8-r30-linux-guard-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            ));
            std::fs::create_dir_all(&root).expect("mkdir root");
            let root = std::fs::canonicalize(&root).expect("canon root");
            let fifo = root.join("blocked.go");
            let st = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(st.success());

            // 1. Write-end pipe ownership (kernel-atomic `fdinfo` check):
            //    - A sibling holding ONLY the READ end (`O_RDONLY`) must NEVER match.
            //    - A sibling that rapidly closes the read end and reuses that exact fd number for
            //      unrelated `O_WRONLY` opens must NEVER match (zero TOCTOU between link & flags).
            //    - A child holding the WRITE end (`O_WRONLY`) of the exact `(mnt_id, ino)` pipe
            //      MUST match.
            let (read_end, write_end) =
                rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).expect("pipe2");
            let read_raw = read_end.as_raw_fd();
            let pipe_link = std::fs::read_link(format!("/proc/self/fd/{read_raw}"))
                .expect("read pipe link")
                .into_os_string();
            let pipe_info = super::super::linux_fdinfo(&format!("/proc/self/fdinfo/{read_raw}"))
                .expect("read pipe fdinfo");
            let pipe_ident = super::super::LinuxPipeIdentity {
                link_target: pipe_link,
                mnt_id: pipe_info.mnt_id.expect("pipe mnt_id"),
                ino: pipe_info.ino.expect("pipe ino"),
            };
            let mut reader_sibling = std::process::Command::new("/bin/sleep")
                .arg("30")
                .stdin(std::process::Stdio::from(read_end))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn read-end sibling");
            let mut writer_child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(write_end))
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn write-end child");
            assert!(
                !super::super::linux_proc_holds_pipe_write_end(
                    reader_sibling.id(),
                    std::slice::from_ref(&pipe_ident),
                ),
                "sibling holding ONLY the O_RDONLY pipe end must never be treated as a write-end holder"
            );
            assert!(
                super::super::linux_proc_holds_pipe_write_end(
                    writer_child.id(),
                    std::slice::from_ref(&pipe_ident),
                ),
                "child holding the O_WRONLY pipe end must be recognized as a write-end holder"
            );
            let _ = reader_sibling.kill();
            let _ = reader_sibling.wait();
            let _ = writer_child.kill();
            let _ = writer_child.wait();

            // Stress-test fd-number reuse: a sibling receives ONLY the monitored pipe's read end
            // on stdin, repeatedly duplicates it onto fd 4 and swaps fd 4 with an `O_WRONLY` open
            // of `/dev/null` in a tight loop while we probe `linux_proc_holds_pipe_write_end`.
            let (reuse_r, reuse_w) =
                rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).expect("reuse pipe2");
            let reuse_raw = reuse_r.as_raw_fd();
            let reuse_ident = super::super::LinuxPipeIdentity {
                link_target: std::fs::read_link(format!("/proc/self/fd/{reuse_raw}"))
                    .expect("reuse link")
                    .into_os_string(),
                mnt_id: super::super::linux_fdinfo(&format!("/proc/self/fdinfo/{reuse_raw}"))
                    .and_then(|i| i.mnt_id)
                    .expect("reuse mnt_id"),
                ino: super::super::linux_fdinfo(&format!("/proc/self/fdinfo/{reuse_raw}"))
                    .and_then(|i| i.ino)
                    .expect("reuse ino"),
            };
            let mut reuse_sibling = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    "i=0; while [ $i -lt 400 ]; do exec 4<&0; exec 4>/dev/null; i=$((i+1)); done",
                ])
                .stdin(std::process::Stdio::from(reuse_r))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn fd-reuse sibling");
            let reuse_pid = reuse_sibling.id();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                assert!(
                    !super::super::linux_proc_holds_pipe_write_end(
                        reuse_pid,
                        std::slice::from_ref(&reuse_ident),
                    ),
                    "sibling reusing monitored read-end fd numbers for unrelated O_WRONLY writes must never match"
                );
                if reuse_sibling.try_wait().ok().flatten().is_some() {
                    break;
                }
            }
            drop(reuse_w);
            let _ = reuse_sibling.kill();
            let _ = reuse_sibling.wait();

            // 2. Reparented FIFO reader (both single-fork and double-fork) when `wchan` is
            //    unreadable (`allow_wchan = false`): because `LinuxSubreaperGuard` sets
            //    `PR_SET_CHILD_SUBREAPER`, reparented orphans stay in our process tree so
            //    `/proc/<orphan>/task/<tid>/syscall` remains readable under Yama `ptrace_scope=1`,
            //    terminates cleanly with `CoreError::Config`, and reaps the orphan cleanly.
            //    Also run concurrent benign guarded commands in a sibling thread to verify zero
            //    cross-thread pipe-ownership or teardown interference.
            let stop_sibling = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = std::sync::Arc::clone(&stop_sibling);
            let sibling_thread = std::thread::spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut ok_cmd = std::process::Command::new("/bin/echo");
                    ok_cmd.arg("concurrent-ok");
                    let out = super::super::run_command_with_fifo_guard(ok_cmd)
                        .expect("concurrent benign guarded command must not fail during FIFO kill");
                    assert!(out.status.success());
                    assert_eq!(out.stdout, b"concurrent-ok\n");
                }
            });
            for (label, script_tpl) in [
                (
                    "single-fork",
                    format!(
                        "/bin/cat \"{}\" &\necho $! > \"{}\"\nexit 0\n",
                        fifo.display(),
                        root.join("orphan-single.pid").display()
                    ),
                ),
                (
                    "double-fork",
                    format!(
                        "(/bin/cat \"{}\" &\necho $! > \"{}\") &\nexit 0\n",
                        fifo.display(),
                        root.join("orphan-double.pid").display()
                    ),
                ),
            ] {
                let pid_file = if label == "single-fork" {
                    root.join("orphan-single.pid")
                } else {
                    root.join("orphan-double.pid")
                };
                let mut orphan_cmd = std::process::Command::new("/bin/sh");
                orphan_cmd.arg("-c").arg(script_tpl);
                let err = super::super::run_command_with_linux_fifo_guard_inner(orphan_cmd, false)
                    .expect_err(
                        "reparented FIFO reader without wchan must return CoreError::Config",
                    );
                assert!(
                    matches!(err, crate::CoreError::Config { .. }),
                    "{label}: {err:?}"
                );
                if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
                    if let Ok(orphan_pid) = pid_str.trim().parse::<u32>() {
                        assert!(
                            !std::path::Path::new(&format!("/proc/{orphan_pid}")).exists(),
                            "{label}: reparented no-wchan orphan PID {orphan_pid} must be killed and reaped"
                        );
                    }
                }
            }
            stop_sibling.store(true, std::sync::atomic::Ordering::Relaxed);
            sibling_thread.join().expect("sibling thread panicked");

            // 3. A quiet reparented child that sleeps silently (no CPU, no pipe bytes) before
            //    writing output MUST NOT be falsely classified as a FIFO reader even when
            //    `allow_wchan = false` under `ptrace_scope=1`.
            let quiet_pid_file = root.join("quiet-orphan.pid");
            let mut quiet_orphan_cmd = std::process::Command::new("/bin/sh");
            quiet_orphan_cmd.arg("-c").arg(format!(
                "(sleep 0.6; echo done) &\necho $! > \"{}\"\nexit 0\n",
                quiet_pid_file.display()
            ));
            let quiet_out =
                super::super::run_command_with_linux_fifo_guard_inner(quiet_orphan_cmd, false)
                    .expect("quiet reparented process without wchan must succeed");
            assert!(quiet_out.status.success());
            assert_eq!(quiet_out.stdout, b"done\n");
            if let Ok(pid_str) = std::fs::read_to_string(&quiet_pid_file) {
                if let Ok(quiet_pid) = pid_str.trim().parse::<u32>() {
                    assert!(
                        !std::path::Path::new(&format!("/proc/{quiet_pid}")).exists(),
                        "quiet reparented orphan PID {quiet_pid} must be reaped after normal exit"
                    );
                }
            }

            // 4. Verify `LinuxSubreaperGuard` enables `PR_SET_CHILD_SUBREAPER` while held,
            //    reparented FIFO readers holding a duplicated `O_CLOEXEC` pipe write end above fd 2
            //    are still detected and terminated, short-lived `(echo done) & exit 0` and
            //    redirected background sleeps leave zero unreaped zombies, and a normal guarded
            //    sleep completes cleanly.
            {
                let _guard = super::super::LinuxSubreaperGuard::acquire();
                assert!(
                    rustix::process::child_subreaper()
                        .expect("get subreaper")
                        .is_some(),
                    "PR_SET_CHILD_SUBREAPER must be active while LinuxSubreaperGuard is held"
                );
            }

            // 4a. Reparented FIFO reader duplicating stdout onto `fd >= 3` with `FD_CLOEXEC`
            //     while redirecting fds 1 and 2 to `/dev/null` must still be detected and killed.
            let cloexec_pid_file = root.join("cloexec-orphan.pid");
            let mut cloexec_cmd = std::process::Command::new("/bin/sh");
            cloexec_cmd.arg("-c").arg(format!(
                "python3 -c 'import os, fcntl, sys; fd = fcntl.fcntl(1, fcntl.F_DUPFD_CLOEXEC, 7); dn = os.open(\"/dev/null\", os.O_WRONLY); os.dup2(dn, 1); os.dup2(dn, 2); os.close(dn); os.open(sys.argv[1], os.O_RDONLY)' \"{}\" &\necho $! > \"{}\"\nexit 0\n",
                fifo.display(),
                cloexec_pid_file.display()
            ));
            let cloexec_err =
                super::super::run_command_with_linux_fifo_guard_inner(cloexec_cmd, false)
                    .expect_err("reparented FIFO reader with duplicated O_CLOEXEC fd >= 3 must return CoreError::Config");
            assert!(
                matches!(cloexec_err, crate::CoreError::Config { .. }),
                "{cloexec_err:?}"
            );
            if let Ok(pid_str) = std::fs::read_to_string(&cloexec_pid_file) {
                if let Ok(cpid) = pid_str.trim().parse::<u32>() {
                    assert!(
                        !std::path::Path::new(&format!("/proc/{cpid}")).exists(),
                        "duplicated O_CLOEXEC FIFO orphan PID {cpid} must be killed and reaped"
                    );
                }
            }

            // 4b. Short-lived adopted children `(echo done) & exit 0` must be reaped synchronously
            //     across 10 consecutive runs without leaking zombies.
            for iter in 0..10 {
                let short_pid_file = root.join(format!("short-orphan-{iter}.pid"));
                let mut short_cmd = std::process::Command::new("/bin/sh");
                short_cmd.arg("-c").arg(format!(
                    "(echo done) &\necho $! > \"{}\"\nexit 0\n",
                    short_pid_file.display()
                ));
                let out = super::super::run_command_with_fifo_guard(short_cmd)
                    .expect("short-lived reparented echo must succeed");
                assert!(out.status.success());
                assert_eq!(out.stdout, b"done\n");
                if let Ok(pid_str) = std::fs::read_to_string(&short_pid_file) {
                    if let Ok(spid) = pid_str.trim().parse::<u32>() {
                        assert!(
                            !std::path::Path::new(&format!("/proc/{spid}")).exists(),
                            "short-lived adopted child PID {spid} leaked as zombie on iter {iter}"
                        );
                    }
                }
            }

            // 4c. Redirected background sleep `(sleep 0.15 >/dev/null 2>&1) & exit 0` must return
            //     promptly and be reaped cleanly by the background reaper once it exits.
            let bg_pid_file = root.join("bg-sleep.pid");
            let mut bg_cmd = std::process::Command::new("/bin/sh");
            bg_cmd.arg("-c").arg(format!(
                "(sleep 0.15 >/dev/null 2>&1) &\necho $! > \"{}\"\nexit 0\n",
                bg_pid_file.display()
            ));
            let bg_out = super::super::run_command_with_fifo_guard(bg_cmd)
                .expect("redirected background sleep must succeed");
            assert!(bg_out.status.success());
            let bg_pid: u32 = std::fs::read_to_string(&bg_pid_file)
                .expect("read bg sleep pid")
                .trim()
                .parse()
                .expect("parse bg sleep pid");
            let reap_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            while std::path::Path::new(&format!("/proc/{bg_pid}")).exists()
                && std::time::Instant::now() < reap_deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            assert!(
                !std::path::Path::new(&format!("/proc/{bg_pid}")).exists(),
                "redirected background sleep PID {bg_pid} must be reaped after exiting"
            );

            // 4d. Detached `setsid` background children (`setsid sleep 0.1 >/dev/null 2>&1 & echo $!; exit 0`)
            //     leave `child_pgid` before PID discovery; verify five consecutive runs AND immediate
            //     `setsid /bin/true` AND multi-child staggered exits leave zero zombies.
            for iter in 0..5 {
                let mut setsid_cmd = std::process::Command::new("/bin/sh");
                setsid_cmd.args([
                    "-c",
                    "setsid /bin/sleep 0.1 >/dev/null 2>&1 & echo $!; exit 0",
                ]);
                let out = super::super::run_command_with_fifo_guard(setsid_cmd)
                    .expect("setsid background sleep must succeed");
                assert!(out.status.success());
                let gpid: u32 = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse()
                    .expect("parse setsid sleep pid");
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
                while std::path::Path::new(&format!("/proc/{gpid}")).exists()
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                assert!(
                    !std::path::Path::new(&format!("/proc/{gpid}")).exists(),
                    "detached setsid sleep PID {gpid} leaked as zombie on iter {iter}"
                );
            }
            for iter in 0..5 {
                let mut setsid_fast = std::process::Command::new("/bin/sh");
                setsid_fast.args(["-c", "setsid /bin/true >/dev/null 2>&1 & echo $!; exit 0"]);
                let out = super::super::run_command_with_fifo_guard(setsid_fast)
                    .expect("setsid fast exit must succeed");
                assert!(out.status.success());
                let gpid: u32 = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse()
                    .expect("parse setsid true pid");
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while std::path::Path::new(&format!("/proc/{gpid}")).exists()
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(
                    !std::path::Path::new(&format!("/proc/{gpid}")).exists(),
                    "detached setsid /bin/true PID {gpid} leaked as zombie on iter {iter}"
                );
            }
            let multi_pid_file = root.join("multi-group.pids");
            let mut multi_cmd = std::process::Command::new("/bin/sh");
            multi_cmd.arg("-c").arg(format!(
                "(/bin/sleep 0.02 >/dev/null 2>&1) &\np1=$!\n(/bin/sleep 0.08 >/dev/null 2>&1) &\np2=$!\nprintf '%s %s\n' \"$p1\" \"$p2\" > \"{}\"\nexit 0\n",
                multi_pid_file.display()
            ));
            let multi_out = super::super::run_command_with_fifo_guard(multi_cmd)
                .expect("staggered multi-child group must succeed");
            assert!(multi_out.status.success());
            let multi_pids: Vec<u32> = std::fs::read_to_string(&multi_pid_file)
                .expect("read multi pids")
                .split_whitespace()
                .map(|s| s.parse::<u32>().expect("parse multi pid"))
                .collect();
            assert_eq!(multi_pids.len(), 2);
            let multi_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            while multi_pids
                .iter()
                .any(|p| std::path::Path::new(&format!("/proc/{p}")).exists())
                && std::time::Instant::now() < multi_deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            for p in multi_pids {
                assert!(
                    !std::path::Path::new(&format!("/proc/{p}")).exists(),
                    "staggered group child PID {p} leaked as zombie"
                );
            }

            let mut sleep_cmd = std::process::Command::new("/bin/sh");
            sleep_cmd.args(["-c", "sleep 0.3; echo ok"]);
            let out = super::super::run_command_with_fifo_guard(sleep_cmd)
                .expect("normal guarded sleep must succeed");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"ok\n");

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
