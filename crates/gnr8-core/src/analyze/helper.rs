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

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// The analyzed module's `go env GOVERSION GOOS GOARCH GOFLAGS CGO_ENABLED GOTOOLCHAIN` reading.
    toolchain: GoToolchain,
    /// The resolved path of the compiled helper that will run.
    binary: PathBuf,
    /// blake3 of that binary's bytes.
    binary_hash: String,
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

    /// Build an identity from literal values, without a toolchain or a compiled binary.
    ///
    /// The cache key is a pure function of these two strings and the analyzed tree, so a test
    /// that varies them proves exactly what a real extractor or toolchain change does — and
    /// proves it on a machine with no `go` at all.
    #[cfg(test)]
    pub(crate) fn for_test(binary_hash: &str, module_toolchain: &str) -> Self {
        Self {
            toolchain: GoToolchain {
                version: module_toolchain
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                selection: "auto".to_string(),
                goos: String::new(),
                goarch: String::new(),
                cgo_enabled: String::new(),
                identity: module_toolchain.to_string(),
                helper_identity: module_toolchain.to_string(),
                helper_download_env: Vec::new(),
            },
            binary: PathBuf::new(),
            binary_hash: binary_hash.to_string(),
        }
    }
}

/// Resolve the extractor identity for `target_dir`, building the helper if it is not cached.
///
/// # Errors
///
/// - [`CoreError::GoToolchainMissing`] if the `go` binary cannot be spawned.
/// - [`CoreError::HelperExit`] if `go env` or the helper build exits non-zero.
/// - [`CoreError::Io`] if the helper source or the built binary cannot be read.
pub(crate) fn goextract_identity(
    target_dir: &str,
    store: Option<&Store>,
) -> Result<ExtractorIdentity, CoreError> {
    let toolchain = go_toolchain("go", target_dir)?;
    let (binary, binary_hash) = goextract_binary("go", &toolchain, store)?;
    Ok(ExtractorIdentity {
        toolchain,
        binary,
        binary_hash,
    })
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
    let identity = goextract_identity(target_dir, None)?;
    run_goextract_with_identity(&identity, target_dir, &[], &[])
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
) -> Result<facts::GoFacts, CoreError> {
    let mut cmd = Command::new(&identity.binary);
    cmd.arg(target_dir);
    cmd.arg("--compact");
    for pattern in route_patterns {
        cmd.args(["--route-package", pattern]);
    }
    for pattern in schema_patterns {
        cmd.args(["--schema-package", pattern]);
    }
    let parsed = run_goextract_command(cmd)?;
    // Refuse the facts BEFORE any caller can cache, lower, or publish them. `go/types` admits
    // only the language version the helper was built with; a helper that is behind the module
    // reports every package gated on the newer release as a load error and still exits 0, so
    // without this the pipeline succeeds and writes a graph that describes nothing.
    if extractor_is_behind_module(&identity.toolchain.version, &parsed.extractor_toolchain) {
        return Err(CoreError::GoToolchainSkew {
            module_toolchain: identity.toolchain.version.clone(),
            helper_toolchain: parsed.extractor_toolchain,
            selection: identity.toolchain.selection.clone(),
            helper_path: identity.binary.display().to_string(),
        });
    }
    Ok(parsed)
}

/// Spawn one prepared `goextract` command from the sidecar directory and parse its stdout.
///
/// The single place a helper spawn failure, a non-zero exit, and malformed stdout each map to
/// their typed error — there is no second categorization path to drift from it.
fn run_goextract_command(mut cmd: Command) -> Result<facts::GoFacts, CoreError> {
    let dir = checked_sidecar_dir("goextract", goextract_dir()?)?;
    cmd.current_dir(dir);
    let output = cmd
        .output()
        .map_err(|source| CoreError::GoToolchainMissing { source })?;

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
#[derive(Debug)]
struct GoToolchain {
    /// `GOVERSION` alone — the toolchain name the `goextract` build is pinned to.
    version: String,
    /// The caller's effective `GOTOOLCHAIN` selection policy, with an unset selection resolved to
    /// the documented default [`GO_TOOLCHAIN_DEFAULT`] rather than left empty.
    selection: String,
    /// Effective `GOOS`, `GOARCH`, and `CGO_ENABLED` read from the user's Go environment so the
    /// isolated `GOENV=off` helper build stays aligned with `helper_identity` even when those
    /// settings were configured via `go env -w`.
    goos: String,
    goarch: String,
    cgo_enabled: String,
    /// The full [`GO_ENV_SETTINGS`] reading for target extraction caching (including normalized
    /// `GOFLAGS` and `GOEXPERIMENT`), with each value unambiguously escaped so embedded newlines or
    /// non-ASCII whitespace can never collide across settings.
    identity: String,
    /// The subset of [`GO_ENV_SETTINGS`] that affects the isolated `goextract` helper build
    /// (`GOFLAGS` and `GOEXPERIMENT` are explicitly cleared when compiling the helper).
    helper_identity: String,
    /// Download and module-cache settings read from the user's effective Go environment (including
    /// `go env -w` files) and forwarded explicitly to the isolated `GOENV=off` helper build so
    /// corporate proxies, private modules, and custom module caches keep working without affecting
    /// `helper_identity`.
    helper_download_env: Vec<(&'static str, String)>,
}

/// The `go env -json` settings that decide a Go extraction.
///
/// Read as JSON so embedded newlines and Unicode whitespace inside values (such as `GOFLAGS`) are
/// preserved verbatim instead of being split or trimmed as lines.
const GO_ENV_SETTINGS: [&str; 7] = [
    "GOVERSION",
    "GOOS",
    "GOARCH",
    "GOFLAGS",
    "GOEXPERIMENT",
    "CGO_ENABLED",
    "GOTOOLCHAIN",
];

/// Download and cache settings forwarded into the `GOENV=off` helper build so users who configured
/// proxies or caches via `go env -w` can still fetch `goextract`'s dependencies and toolchains.
const GO_HELPER_DOWNLOAD_ENV_SETTINGS: [&str; 11] = [
    "GOPROXY",
    "GOPRIVATE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOSUMDB",
    "GOINSECURE",
    "GOMODCACHE",
    "GOCACHE",
    "GOTMPDIR",
    "GOPATH",
    "GOAUTH",
];

/// The `GOTOOLCHAIN` policy an UNSET `GOTOOLCHAIN` means: Go's own documented default. An unset
/// setting reads as an empty value, and the empty string is not a policy `go build` accepts, so the
/// effective policy is what the build pin has to preserve.
const GO_TOOLCHAIN_DEFAULT: &str = "auto";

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
            stdout: stdout.to_string(),
        })?;
    let serde_json::Value::Object(map) = parsed else {
        return Err(CoreError::GoEnvUnreadable {
            requested: settings.join(" "),
            expected: settings.len(),
            found: 0,
            stdout: stdout.to_string(),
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
            stdout: stdout.to_string(),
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

/// The [`GoToolchain`] a [`GO_ENV_SETTINGS`] `go env -json` reading describes.
///
/// Pure so the real-world readings — including an unset `GOTOOLCHAIN` — are testable on a machine
/// with no `go` at all.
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
    let goos = value("GOOS").to_string();
    let goarch = value("GOARCH").to_string();
    let cgo_enabled = value("CGO_ENABLED").to_string();
    let identity = reading
        .iter()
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
        .filter(|(setting, _)| !matches!(*setting, "GOFLAGS" | "GOEXPERIMENT"))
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
    Ok(GoToolchain {
        version,
        selection,
        goos,
        goarch,
        cgo_enabled,
        identity,
        helper_identity,
        helper_download_env,
    })
}

fn go_toolchain_with_command(mut cmd: Command) -> Result<GoToolchain, CoreError> {
    let output = cmd
        .output()
        .map_err(|source| CoreError::GoToolchainMissing { source })?;
    if !output.status.success() {
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    go_toolchain_from_env(&String::from_utf8_lossy(&output.stdout))
}

fn go_toolchain(go_bin: &str, target_dir: &str) -> Result<GoToolchain, CoreError> {
    let mut cmd = Command::new(go_bin);
    cmd.arg("env")
        .arg("-json")
        .args(GO_ENV_SETTINGS)
        .args(GO_HELPER_DOWNLOAD_ENV_SETTINGS)
        .current_dir(target_dir);
    go_toolchain_with_command(cmd)
}

fn apply_helper_build_env(cmd: &mut Command, toolchain: &GoToolchain) {
    // Isolate the helper build from ambient workspace/env settings (`GOWORK`, `GOENV`, `GOFLAGS`,
    // `GOEXPERIMENT`): `goextract` is a standalone host tool, not part of the target repository's
    // workspace or build flags. Pin `GOTOOLCHAIN` (plus `GOOS`/`GOARCH`/`CGO_ENABLED` when
    // present) to the target's probed settings so `GOENV=off` never drifts from `helper_identity`,
    // and forward download/cache settings read from the user's effective Go env (including
    // `go env -w`) so corporate proxies and custom module caches keep working under `GOENV=off`.
    cmd.env("GOWORK", "off")
        .env("GOENV", "off")
        .env("GOFLAGS", "")
        .env("GOEXPERIMENT", "")
        .env(
            "GOTOOLCHAIN",
            goextract_build_toolchain(&toolchain.version, &toolchain.selection),
        );
    for (setting, value) in [
        ("GOOS", toolchain.goos.as_str()),
        ("GOARCH", toolchain.goarch.as_str()),
        ("CGO_ENABLED", toolchain.cgo_enabled.as_str()),
    ] {
        if !value.is_empty() {
            cmd.env(setting, value);
        }
    }
    for (setting, value) in &toolchain.helper_download_env {
        cmd.env(setting, value);
    }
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
    hasher.update(b"gnr8-goextract-binary-cache-v3\n");
    hasher.update(source_hash.as_bytes());
    hasher.update(b"\ntoolchain\n");
    hasher.update(toolchain.as_bytes());
    hasher.finalize().to_hex().to_string()
}

const HELPER_BINARY_META_VERSION: u32 = 1;
const HELPER_BINARY_META_FILE: &str = "goextract.meta.json";
const HELPER_BINARY_LOCK_FILE: &str = ".build.lock";
const MAX_HELPER_META_BYTES: u64 = 64 * 1024;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct HelperBinaryMeta {
    version: u32,
    cache_key: String,
    binary_len: u64,
    binary_hash: String,
}

static GOEXTRACT_TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn goextract_binary_name() -> &'static str {
    if cfg!(windows) {
        "goextract.exe"
    } else {
        "goextract"
    }
}

fn open_temp_goextract_dir(cache_key: &str) -> Result<(PathBuf, Dir), CoreError> {
    let base = std::env::temp_dir().join("gnr8-goextract");
    store::open_private_dir_under(&base, &[cache_key]).map_err(|source| CoreError::Io {
        message: format!(
            "failed to create goextract cache dir {}: {source}",
            base.join(cache_key).display()
        ),
    })
}

fn is_valid_blake3_hex(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Verify a cached `goextract` binary through capability-relative no-follow opens against its
/// sidecar integrity metadata.
///
/// Returns `Some(binary_hash)` only when `goextract.meta.json` is a regular file within
/// [`MAX_HELPER_META_BYTES`] matching `cache_key` and `binary_name` is an executable regular file
/// with the exact recorded length and BLAKE3 digest. Never follows symlinks, never blocks on a
/// FIFO, and never unlinks existing files (so a concurrent reader never sees its binary disappear).
fn verify_cached_goextract_binary_in_dir(
    dir: &Dir,
    binary_name: &str,
    cache_key: &str,
) -> Option<String> {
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
    let file = store::open_readonly_nofollow_nonblock(dir, binary_name).ok()?;
    let fs_meta = file.metadata().ok()?;
    if !fs_meta.is_file() || fs_meta.len() != meta.binary_len {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if fs_meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    let (actual_len, actual_hash) = blake3_open_file(&file).ok()?;
    if actual_len != meta.binary_len || actual_hash != meta.binary_hash {
        return None;
    }
    Some(actual_hash)
}

fn write_helper_binary_meta_in_dir(dir: &Dir, meta: &HelperBinaryMeta) {
    let Ok(bytes) = serde_json::to_vec(meta) else {
        return;
    };
    let _ = store::write_atomically_in_dir(dir, HELPER_BINARY_META_FILE, &bytes);
}

fn allocate_helper_temp_name(dir: &Dir, binary_name: &str) -> Result<String, CoreError> {
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = GOEXTRACT_TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = format!(".{binary_name}.{pid}.{seq}.tmp");
        match dir.symlink_metadata(&candidate) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {}
            Err(err) => {
                return Err(CoreError::Io {
                    message: format!(
                        "failed to inspect temporary goextract staging name {candidate}: {err}"
                    ),
                });
            }
        }
    }
    Err(CoreError::Io {
        message: "failed to allocate a unique temporary goextract binary name".to_string(),
    })
}

fn build_and_publish_goextract_locked(
    go_bin: &str,
    root: &std::path::Path,
    toolchain: &GoToolchain,
    cache_key: &str,
    dir_path: &std::path::Path,
    dir: &Dir,
    binary_name: &str,
) -> Result<(PathBuf, String), CoreError> {
    let binary = dir_path.join(binary_name);
    if let Some(verified_hash) = verify_cached_goextract_binary_in_dir(dir, binary_name, cache_key)
    {
        return Ok((binary, verified_hash));
    }

    let tmp_name = allocate_helper_temp_name(dir, binary_name)?;
    let abs_tmp = if dir_path.is_absolute() {
        dir_path.join(&tmp_name)
    } else {
        std::env::current_dir()
            .map_err(|source| CoreError::Io {
                message: format!("failed to resolve current directory for helper build: {source}"),
            })?
            .join(dir_path)
            .join(&tmp_name)
    };
    let mut build_cmd = Command::new(go_bin);
    build_cmd
        .args(["build", "-o"])
        .arg(&abs_tmp)
        .arg(".")
        .current_dir(root);
    apply_helper_build_env(&mut build_cmd, toolchain);
    let output = build_cmd.output().map_err(|source| {
        let _ = dir.remove_file(&tmp_name);
        CoreError::GoToolchainMissing { source }
    })?;
    if !output.status.success() {
        let _ = dir.remove_file(&tmp_name);
        return Err(CoreError::HelperExit {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    // Verify the compiled output through the capability directory handle before publishing.
    let (binary_len, binary_hash) = store::open_readonly_nofollow_nonblock(dir, &tmp_name)
        .ok()
        .filter(|file| {
            file.metadata().is_ok_and(|meta| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    meta.is_file() && meta.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    meta.is_file()
                }
            })
        })
        .and_then(|file| blake3_open_file(&file).ok())
        .filter(|(len, _)| *len > 0)
        .ok_or_else(|| {
            let _ = dir.remove_file(&tmp_name);
            CoreError::Io {
                message: format!(
                    "goextract build succeeded but produced no readable binary at {}",
                    abs_tmp.display()
                ),
            }
        })?;
    if let Err(err) = dir.rename(&tmp_name, dir, binary_name) {
        let _ = dir.remove_file(&tmp_name);
        if let Some(verified_hash) =
            verify_cached_goextract_binary_in_dir(dir, binary_name, cache_key)
        {
            return Ok((binary, verified_hash));
        }
        return Err(CoreError::Io {
            message: format!(
                "failed to publish compiled goextract helper {}: {err}",
                binary.display()
            ),
        });
    }
    write_helper_binary_meta_in_dir(
        dir,
        &HelperBinaryMeta {
            version: HELPER_BINARY_META_VERSION,
            cache_key: cache_key.to_string(),
            binary_len,
            binary_hash: binary_hash.clone(),
        },
    );
    Ok((binary, binary_hash))
}

fn goextract_binary(
    go_bin: &str,
    toolchain: &GoToolchain,
    store: Option<&Store>,
) -> Result<(PathBuf, String), CoreError> {
    let root = checked_sidecar_dir("goextract", goextract_dir()?)?;
    // The binary is goextract's source AND the toolchain that compiled it: a Go upgrade changes the
    // binary's behavior without moving one byte of source. Keying on source alone hands a user whose
    // toolchain moved the binary the PREVIOUS one built, which then reports every dependency file
    // gated on the new release as a `source.load.failed` load error.
    let cache_key =
        goextract_binary_cache_dir_name(&goextract_source_hash(&root)?, &toolchain.helper_identity);
    let binary_name = goextract_binary_name();

    if let Some((store_path, store_dir)) =
        store.and_then(|s| s.open_helper_dir("goextract", &cache_key))
    {
        if let Some(verified_hash) =
            verify_cached_goextract_binary_in_dir(&store_dir, binary_name, &cache_key)
        {
            return Ok((store_path.join(binary_name), verified_hash));
        }
        // Only build inside the store if it is writable and lockable; an unwritable or read-only
        // store is treated as a miss so runs never fail over the shared cache.
        if let Ok(lock_file) = store::open_lock_file_nofollow(&store_dir, HELPER_BINARY_LOCK_FILE) {
            if fs2::FileExt::lock_exclusive(&lock_file).is_ok() {
                let res = build_and_publish_goextract_locked(
                    go_bin,
                    &root,
                    toolchain,
                    &cache_key,
                    &store_path,
                    &store_dir,
                    binary_name,
                );
                let _ = fs2::FileExt::unlock(&lock_file);
                return res;
            }
        }
    }

    let (local_path, local_dir) = open_temp_goextract_dir(&cache_key)?;
    if let Some(verified_hash) =
        verify_cached_goextract_binary_in_dir(&local_dir, binary_name, &cache_key)
    {
        return Ok((local_path.join(binary_name), verified_hash));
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
    let res = build_and_publish_goextract_locked(
        go_bin,
        &root,
        toolchain,
        &cache_key,
        &local_path,
        &local_dir,
        binary_name,
    );
    let _ = fs2::FileExt::unlock(&lock_file);
    res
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

pub(crate) fn goextract_source_hash(root: &std::path::Path) -> Result<String, CoreError> {
    let mut files = Vec::new();
    collect_goextract_source_files(root, &mut files)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-goextract-binary-cache-v1\n");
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
        let bytes = std::fs::read(&path).map_err(|source| CoreError::Io {
            message: format!(
                "failed to read goextract source {} for helper cache key: {source}",
                path.display()
            ),
        })?;
        hasher.update(blake3_hex(&bytes).as_bytes());
        hasher.update(b"\0");
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_goextract_source_files(
    dir: &std::path::Path,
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
            if matches!(name, ".git" | "target" | "vendor") {
                continue;
            }
            collect_goextract_source_files(&path, out)?;
            continue;
        }
        if name == "go.mod"
            || name == "go.sum"
            || path.extension().and_then(|ext| ext.to_str()) == Some("go")
        {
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
            "GOFLAGS": "",
            "GOEXPERIMENT": "",
            "CGO_ENABLED": "1",
            "GOTOOLCHAIN": ""
        }"#;

        #[test]
        fn an_unset_gotoolchain_is_the_default_policy_not_the_next_setting() {
            let toolchain =
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("seven settings in JSON");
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
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("seven settings in JSON");
            assert_eq!(
                super::super::goextract_build_toolchain(&toolchain.version, &toolchain.selection),
                "go1.26.5+auto"
            );
        }

        /// A machine that DOES carry an explicit selection is unchanged — the fixtures' reading.
        #[test]
        fn an_explicit_selection_is_read_verbatim() {
            let toolchain = go_toolchain_from_env(
                r#"{"GOVERSION":"go1.26.5","GOOS":"linux","GOARCH":"amd64","GOFLAGS":"","GOEXPERIMENT":"","CGO_ENABLED":"1","GOTOOLCHAIN":"local"}"#,
            )
            .expect("seven settings in JSON");
            assert_eq!(toolchain.version, "go1.26.5");
            assert_eq!(toolchain.selection, "local");
            assert_eq!(
                super::super::goextract_build_toolchain(&toolchain.version, &toolchain.selection),
                "local"
            );
        }

        /// Every setting is named in the identity, so the cache key distinguishes an unset
        /// `GOTOOLCHAIN` from any other setting being unset — and no later reader can take a value
        /// positionally.
        #[test]
        fn the_identity_names_every_setting() {
            let toolchain =
                go_toolchain_from_env(UNSET_GOTOOLCHAIN_READING).expect("seven settings in JSON");
            assert_eq!(
                toolchain.identity,
                "GOVERSION=\"go1.26.5\"\nGOOS=\"linux\"\nGOARCH=\"amd64\"\nGOFLAGS=\"\"\nGOEXPERIMENT=\"\"\nCGO_ENABLED=\"1\"\nGOTOOLCHAIN=\"\""
            );
        }

        /// A reading missing requested settings is a typed error, never a guess.
        #[test]
        fn a_missing_setting_is_a_typed_error() {
            let err = go_toolchain_from_env(
                r#"{"GOVERSION":"go1.26.5","GOOS":"linux","GOARCH":"amd64"}"#,
            )
            .expect_err("three settings cannot describe seven");
            assert!(
                matches!(
                    err,
                    CoreError::GoEnvUnreadable {
                        expected: 7,
                        found: 3,
                        ..
                    }
                ),
                "expected GoEnvUnreadable, got {err:?}"
            );
            let text = err.to_string();
            assert!(text.contains("GOTOOLCHAIN"), "{text}");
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
                .expect("seven settings in JSON");
            assert_eq!(
                reading,
                vec![
                    ("GOVERSION", "go1.26.5".to_string()),
                    ("GOOS", "linux".to_string()),
                    ("GOARCH", "amd64".to_string()),
                    ("GOFLAGS", String::new()),
                    ("GOEXPERIMENT", String::new()),
                    ("CGO_ENABLED", "1".to_string()),
                    ("GOTOOLCHAIN", String::new()),
                ]
            );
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
            apply_helper_build_env, go_toolchain_from_env, go_toolchain_with_command,
            goextract_identity, normalize_goflags_for_identity, open_temp_goextract_dir,
            verify_cached_goextract_binary_in_dir, write_helper_binary_meta_in_dir,
            HelperBinaryMeta, GO_ENV_SETTINGS, GO_HELPER_DOWNLOAD_ENV_SETTINGS,
            HELPER_BINARY_META_FILE, HELPER_BINARY_META_VERSION,
        };
        use crate::manifest::blake3_file;
        use crate::store::Store;

        fn set_executable(path: &std::path::Path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
            assert!(
                fallback.starts_with(std::env::temp_dir().join("gnr8-goextract")),
                "expected fallback under temp_dir/gnr8-goextract, got {}",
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
            let bin = dir_path.join("goextract");
            let meta_path = dir_path.join(HELPER_BINARY_META_FILE);
            std::fs::write(&bin, b"valid helper binary payload").unwrap();
            set_executable(&bin);
            let (len, hash) = blake3_file(&bin).unwrap();
            write_helper_binary_meta_in_dir(
                &dir,
                &HelperBinaryMeta {
                    version: HELPER_BINARY_META_VERSION,
                    cache_key: key.clone(),
                    binary_len: len,
                    binary_hash: hash.clone(),
                },
            );

            assert_eq!(
                verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).as_deref(),
                Some(hash.as_str())
            );

            // Same-length 1-byte corruption is rejected without unlinking the file out from under
            // a concurrent reader; the caller atomically renames its rebuilt binary into place.
            std::fs::write(&bin, b"valid helper binary payloaX").unwrap();
            set_executable(&bin);
            assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());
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
            );
            assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());
            assert!(bin.exists());

            // Binary without metadata sidecar is rejected.
            let _ = std::fs::remove_file(&meta_path);
            std::fs::write(&bin, b"unverified").unwrap();
            set_executable(&bin);
            assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());

            // Restore valid entry, then verify Unix non-executable, symlink, and FIFO rejections.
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
            );
            assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_some());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                // Non-executable binary is rejected.
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());
                set_executable(&bin);

                // Symlinked binary is rejected.
                let outside = root.join("outside-bin");
                std::fs::write(&outside, b"valid helper binary payload").unwrap();
                set_executable(&outside);
                let _ = std::fs::remove_file(&bin);
                std::os::unix::fs::symlink(&outside, &bin).unwrap();
                assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());

                // Planted FIFO at binary or metadata completes immediately without blocking.
                let _ = std::fs::remove_file(&bin);
                assert!(std::process::Command::new("mkfifo")
                    .arg(&bin)
                    .status()
                    .unwrap()
                    .success());
                assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());

                let _ = std::fs::remove_file(&meta_path);
                assert!(std::process::Command::new("mkfifo")
                    .arg(&meta_path)
                    .status()
                    .unwrap()
                    .success());
                assert!(verify_cached_goextract_binary_in_dir(&dir, "goextract", &key).is_none());
            }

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
            let mk = |goflags: &str, goexp: &str| {
                serde_json::json!({
                    "GOVERSION": "go1.27.0",
                    "GOOS": "linux",
                    "GOARCH": "amd64",
                    "GOFLAGS": goflags,
                    "GOEXPERIMENT": goexp,
                    "CGO_ENABLED": "1",
                    "GOTOOLCHAIN": "auto"
                })
                .to_string()
            };
            let base = go_toolchain_from_env(&mk("", "")).unwrap();
            let with_p = go_toolchain_from_env(&mk("-p=4", "")).unwrap();
            let with_double_p = go_toolchain_from_env(&mk("--p=12", "")).unwrap();
            let with_trimpath = go_toolchain_from_env(&mk("-trimpath", "")).unwrap();
            let with_bad_p = go_toolchain_from_env(&mk("-p 4", "")).unwrap();
            let with_exp = go_toolchain_from_env(&mk("", "arenas")).unwrap();

            assert_eq!(base.identity, with_p.identity);
            assert_eq!(base.identity, with_double_p.identity);
            assert_ne!(base.identity, with_trimpath.identity);
            assert_ne!(base.identity, with_bad_p.identity);
            assert_ne!(base.identity, with_exp.identity);
            assert_eq!(base.helper_identity, with_exp.helper_identity);
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn helper_build_forwards_goenv_download_and_target_settings_while_isolating_build_flags() {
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
                    "GOPROXY={fake_proxy}\nGOMODCACHE={}\nGOCACHE={}\nGONOPROXY=corp.example\nCGO_ENABLED=0\nGOFLAGS=-mod=mod\nGOEXPERIMENT=arenas\n",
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
                .env("GOENV", &env_file)
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
                .env_remove("CGO_ENABLED")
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
                .env("GOENV", "off")
                .env("CGO_ENABLED", "0")
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
                .env_remove("GOFLAGS")
                .env_remove("GOEXPERIMENT")
                .current_dir(&dir);
            let tc_plain = go_toolchain_with_command(probe_plain).expect("probe plain");

            // Download/cache settings must NOT pollute helper_identity.
            assert_eq!(tc_with_proxy.helper_identity, tc_plain.helper_identity);

            // Applying helper build env under GOENV=off must preserve the user's GOPROXY,
            // GOMODCACHE, GOCACHE, GONOPROXY, and CGO_ENABLED from the env file while still
            // isolating GOFLAGS/GOEXPERIMENT/GOWORK.
            let mut check = std::process::Command::new("go");
            check
                .args([
                    "env",
                    "-json",
                    "GOPROXY",
                    "GOMODCACHE",
                    "GOCACHE",
                    "GONOPROXY",
                    "CGO_ENABLED",
                    "GOFLAGS",
                    "GOEXPERIMENT",
                    "GOWORK",
                ])
                .env("GOENV", &env_file)
                .env_remove("GOPROXY")
                .env_remove("GOMODCACHE")
                .env_remove("GOCACHE")
                .env_remove("GONOPROXY")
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
            assert_eq!(parsed["CGO_ENABLED"].as_str(), Some("0"));
            assert_eq!(parsed["GOFLAGS"].as_str(), Some(""));
            assert_eq!(parsed["GOEXPERIMENT"].as_str(), Some(""));
            assert_eq!(parsed["GOWORK"].as_str(), Some("off"));

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn concurrent_store_helper_builds_and_readonly_store_behave_cleanly() {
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
            let store_root = root.join("store");

            // Two concurrent cold builds into the same Store must serialize cleanly and return
            // identical verified binary paths and hashes.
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
            assert!(id1.binary.starts_with(&store_root));
            assert_eq!(id1.binary, id2.binary);
            assert_eq!(id1.binary_hash, id2.binary_hash);

            // A read-only Store with a valid pre-populated entry must still hit without writing.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                let leaf_dir = id1.binary.parent().unwrap().to_path_buf();
                std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let store = Store::at(store_root.clone());
                let ro_hit = goextract_identity(fixture, Some(&store))
                    .expect("pre-populated read-only store must still hit");
                assert_eq!(ro_hit.binary, id1.binary);
                assert_eq!(ro_hit.binary_hash, id1.binary_hash);

                // A read-only empty Store must be treated as a miss (falling back to temp dir),
                // never failing the run.
                let ro_empty_root = root.join("ro-empty-store");
                std::fs::create_dir_all(&ro_empty_root).unwrap();
                std::fs::set_permissions(&ro_empty_root, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let ro_empty = Store::at(ro_empty_root.clone());
                let fallback = goextract_identity(fixture, Some(&ro_empty))
                    .expect("unwritable store must fall back to local temp dir");
                assert!(
                    fallback
                        .binary
                        .starts_with(std::env::temp_dir().join("gnr8-goextract")),
                    "expected fallback in temp dir, got {}",
                    fallback.binary.display()
                );

                // Restore writable permissions so cleanup succeeds.
                let _ = std::fs::set_permissions(&leaf_dir, std::fs::Permissions::from_mode(0o700));
                let _ = std::fs::set_permissions(
                    &ro_empty_root,
                    std::fs::Permissions::from_mode(0o700),
                );
            }

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
