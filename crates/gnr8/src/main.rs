//! gnr8 binary entry point — the orchestrator + trusted writer (D-09).
//!
//! gnr8 is configured ONLY by code: `gnr8 init` scaffolds a `.gnr8/` Rust crate (the pipeline), and
//! every generating command builds that crate once, runs the resulting worker, and drives a framed
//! protocol over its stdio. The host executes every built-in stage itself and asks the worker only
//! for the stages the user wrote; then it owns the writes (the ownership manifest, no-op skip, edit
//! protection). There is no TOML config anywhere. Each command surfaces real errors (a missing
//! `.gnr8/`, a compile error in the user's pipeline, a missing Go toolchain) through this `anyhow`
//! boundary as a clean stderr message + a deliberate non-zero exit, never a panic (RUST-04).

mod changes;
mod cli;
mod doctor;
mod render;
mod verify;
mod watch;

use anyhow::{bail, Context as _, Result};
use clap::Parser;
use cli::{Cli, Commands, GuideTopic, InspectAction, SdkPreset, SourcePreset};
use gnr8_engine::store::Store;
use gnr8_engine::worker::WorkerPolicy;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// The gnr8 host: parse argv, resolve the trust policy, dispatch.
///
/// `init` and `guide` never touch `.gnr8/`. Every other command builds and runs the project's
/// worker, which is trusted-code execution — `--no-build` and `--no-execute` are how a caller
/// withholds that consent.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let output = Output::new(cli.json, cli.verbose);
    let policy = worker_policy(&cli);

    match &cli.command {
        Commands::Inspect { action } => run_inspect(action, policy, output),
        Commands::Init {
            source,
            sdk,
            upgrade,
        } => run_init(*source, *sdk, *upgrade, output),
        Commands::Guide { topic } => run_guide(*topic, output),
        Commands::Generate { force } => run_generate(*force, policy, output),
        Commands::Check => run_check(policy, output),
        Commands::Verify => run_verify(policy, output),
        Commands::Changes {
            base,
            exempt_tag,
            gate_operation,
            markdown,
            markdown_output,
            json_output,
            graph_only,
        } => run_changes(
            &ChangesRequest {
                base_reference: base,
                exempt_tags: exempt_tag,
                gate_operations: gate_operation,
                markdown: *markdown,
                markdown_output: markdown_output.as_deref(),
                json_output: json_output.as_deref(),
                graph_only: *graph_only,
            },
            policy,
            output,
        ),
        Commands::Watch { debounce_ms } => run_watch(*debounce_ms, policy, output),
        Commands::Doctor => run_doctor(policy, output),
    }
}

struct ChangesRequest<'a> {
    base_reference: &'a str,
    exempt_tags: &'a [String],
    gate_operations: &'a [cli::GateOperation],
    markdown: bool,
    markdown_output: Option<&'a Path>,
    json_output: Option<&'a Path>,
    graph_only: bool,
}

static REPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FdAlias {
    /// One of this process's own file descriptors (`/dev/std{in,out,err}`, `/dev/fd/N`,
    /// `/proc/{self,thread-self,<self_pid>}/fd/N`, or `/proc/.../task/<tid>/fd/N`).
    OwnFd(u32),
    /// A file descriptor in another process's `/proc/<pid>/fd/N` (or `/task/<tid>/fd/N`).
    ForeignFd { pid: u32, fd: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectStream {
    Stdin,
    Stdout,
    Stderr,
    /// Another open fd alias (e.g. `/dev/fd/3`, `/proc/<pid>/fd/3`) that may target a regular
    /// file, pipe, or device; pinned on Unix to the underlying descriptor's `(dev, ino)` and
    /// regular-file status (`fstat` via `/dev/fd/N` on macOS/FreeBSD, `stat` on Linux).
    FdAliasAppend {
        #[cfg(unix)]
        expected_identity: (u64, u64),
        #[cfg(unix)]
        is_regular_file: bool,
    },
    /// Non-regular special file (FIFO, `/dev/null`, `/dev/full`, etc.) that must remain
    /// non-regular and match its observed `(dev, ino)` on Unix when opened for writing.
    SpecialAppend {
        #[cfg(unix)]
        expected_identity: (u64, u64),
        #[cfg(unix)]
        expect_fifo: bool,
    },
}

enum ResolvedDestination {
    /// Non-regular special file or fd alias written directly without temp-file replacement.
    Direct { path: PathBuf, stream: DirectStream },
    /// Regular file (existing or to be created) published atomically via a sibling temp file.
    Regular(PathBuf),
}

impl ResolvedDestination {
    fn path(&self) -> &Path {
        match self {
            Self::Direct { path, .. } | Self::Regular(path) => path,
        }
    }

    fn stream(&self) -> Option<DirectStream> {
        match self {
            Self::Direct { stream, .. } => Some(*stream),
            Self::Regular(_) => None,
        }
    }
}

fn validate_report_path_syntax(path: &Path, label: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("{label} path must not be empty");
    }
    let raw = path.to_string_lossy();
    let ends_with_dir_component = raw == "."
        || raw == ".."
        || raw.ends_with('/')
        || raw.ends_with("/.")
        || raw.ends_with("/..")
        || (cfg!(windows)
            && (raw.ends_with('\\') || raw.ends_with(r"\.") || raw.ends_with(r"\..")));
    if ends_with_dir_component {
        bail!(
            "{label} path {} must name a file, not a directory",
            path.display()
        );
    }
    Ok(())
}

fn parse_u32_decimal(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn classify_fd_alias(path: &Path) -> Option<FdAlias> {
    let mut parts: Vec<&str> = Vec::new();
    let mut saw_root = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => saw_root = true,
            Component::CurDir => {}
            Component::Normal(os) => parts.push(os.to_str()?),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    if !saw_root {
        return None;
    }
    let self_pid = std::process::id();
    let classify_proc = |proc_id: &str, fd_str: &str| -> Option<FdAlias> {
        let fd = parse_u32_decimal(fd_str)?;
        if proc_id == "self" || proc_id == "thread-self" {
            return Some(FdAlias::OwnFd(fd));
        }
        let pid = parse_u32_decimal(proc_id)?;
        if pid == self_pid {
            Some(FdAlias::OwnFd(fd))
        } else {
            Some(FdAlias::ForeignFd { pid, fd })
        }
    };
    match parts.as_slice() {
        ["dev", "stdin"] => Some(FdAlias::OwnFd(0)),
        ["dev", "stdout"] => Some(FdAlias::OwnFd(1)),
        ["dev", "stderr"] => Some(FdAlias::OwnFd(2)),
        ["dev", "fd", fd] => parse_u32_decimal(fd).map(FdAlias::OwnFd),
        ["proc", proc_id, "fd", fd] => classify_proc(proc_id, fd),
        ["proc", proc_id, "task", tid, "fd", fd] => {
            let _ = parse_u32_decimal(tid)?;
            classify_proc(proc_id, fd)
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn linux_fd_is_read_only(fdinfo_path: &str) -> Option<bool> {
    let text = std::fs::read_to_string(fdinfo_path).ok()?;
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("flags:") {
            let flags = u64::from_str_radix(val.trim(), 8).ok()?;
            // O_ACCMODE is bits 0..2; O_RDONLY is 0 (`flags & 0o3 == 0`).
            return Some(flags.trailing_zeros() >= 2);
        }
    }
    None
}

// Unix targets inspect fd metadata (via `/proc/.../fdinfo` on Linux or `fstat` of `/dev/fd/N` on
// macOS/FreeBSD) and can return `Err`; non-Unix targets classify fd aliases infallibly.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn resolve_fd_alias(
    alias: FdAlias,
    original: &Path,
    label: &str,
    #[cfg(unix)] path_meta: &std::fs::Metadata,
) -> Result<DirectStream> {
    #[cfg(target_os = "linux")]
    {
        let fdinfo_path = match alias {
            FdAlias::OwnFd(fd) => format!("/proc/self/fdinfo/{fd}"),
            FdAlias::ForeignFd { pid, fd } => format!("/proc/{pid}/fdinfo/{fd}"),
        };
        if linux_fd_is_read_only(&fdinfo_path) == Some(true) {
            bail!(
                "failed to open {label} at {}: file descriptor is not open for writing",
                original.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (original, label);
    Ok(match alias {
        FdAlias::OwnFd(0) => DirectStream::Stdin,
        FdAlias::OwnFd(1) => DirectStream::Stdout,
        FdAlias::OwnFd(2) => DirectStream::Stderr,
        #[cfg(target_os = "linux")]
        FdAlias::OwnFd(_) | FdAlias::ForeignFd { .. } => {
            use std::os::unix::fs::MetadataExt;
            DirectStream::FdAliasAppend {
                expected_identity: (path_meta.dev(), path_meta.ino()),
                is_regular_file: path_meta.file_type().is_file(),
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        FdAlias::OwnFd(fd_num) => {
            use std::os::unix::fs::MetadataExt;
            let _ = path_meta;
            // On macOS (devfs) and FreeBSD (fdescfs), `stat("/dev/fd/N")` reports the virtual
            // filesystem's `st_dev` (and truncated pipe inode), whereas opening `/dev/fd/N`
            // duplicates fd `N` so `fstat` returns the underlying descriptor's real `(dev, ino)`.
            let fd_path = format!("/dev/fd/{fd_num}");
            #[cfg(target_vendor = "apple")]
            let dup_file = {
                use rustix::fs::{openat, Mode, OFlags, CWD};
                let fd = openat(
                    CWD,
                    fd_path.as_str(),
                    OFlags::WRONLY | OFlags::APPEND | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(std::io::Error::from)
                .with_context(|| format!("failed to open {label} at {}", original.display()))?;
                std::fs::File::from(fd)
            };
            #[cfg(not(target_vendor = "apple"))]
            let dup_file = std::fs::OpenOptions::new()
                .append(true)
                .open(&fd_path)
                .with_context(|| format!("failed to open {label} at {}", original.display()))?;
            let fd_meta = dup_file
                .metadata()
                .with_context(|| format!("failed to inspect {label} at {}", original.display()))?;
            DirectStream::FdAliasAppend {
                expected_identity: (fd_meta.dev(), fd_meta.ino()),
                is_regular_file: fd_meta.file_type().is_file(),
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        FdAlias::ForeignFd { .. } => {
            use std::os::unix::fs::MetadataExt;
            DirectStream::FdAliasAppend {
                expected_identity: (path_meta.dev(), path_meta.ino()),
                is_regular_file: path_meta.file_type().is_file(),
            }
        }
        #[cfg(not(unix))]
        FdAlias::OwnFd(_) | FdAlias::ForeignFd { .. } => DirectStream::FdAliasAppend {},
    })
}

fn detect_fd_alias_in_chain(
    abs: &Path,
    original: &Path,
    expansions: &mut usize,
) -> Result<Option<FdAlias>> {
    const MAX_SYMLINK_EXPANSIONS: usize = 40;
    if let Some(alias) = classify_fd_alias(abs) {
        return Ok(Some(alias));
    }
    let components: Vec<Component<'_>> = abs.components().collect();
    let mut prefix = PathBuf::new();
    for (idx, &component) in components.iter().enumerate() {
        let is_last = idx + 1 == components.len();
        match component {
            Component::Prefix(p) => prefix.push(p.as_os_str()),
            Component::RootDir => prefix.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&prefix) {
                    prefix = canon;
                }
                prefix.pop();
            }
            Component::Normal(part) => {
                prefix.push(part);
                if is_last {
                    if let Some(alias) = classify_fd_alias(&prefix) {
                        return Ok(Some(alias));
                    }
                }
                if std::fs::symlink_metadata(&prefix)
                    .is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    *expansions += 1;
                    if *expansions > MAX_SYMLINK_EXPANSIONS {
                        bail!(
                            "too many levels of symbolic links while resolving report output {}",
                            original.display()
                        );
                    }
                    let target = std::fs::read_link(&prefix).with_context(|| {
                        format!("failed to read symbolic link {}", prefix.display())
                    })?;
                    let mut expanded = if target.is_absolute() {
                        target
                    } else {
                        prefix
                            .parent()
                            .map_or_else(|| target.clone(), |parent| parent.join(&target))
                    };
                    if is_last {
                        if let Some(alias) = classify_fd_alias(&expanded) {
                            return Ok(Some(alias));
                        }
                        return detect_fd_alias_in_chain(&expanded, original, expansions);
                    }
                    for rest in &components[idx + 1..] {
                        expanded.push(rest.as_os_str());
                    }
                    return detect_fd_alias_in_chain(&expanded, original, expansions);
                }
            }
        }
    }
    Ok(None)
}

fn resolve_report_destination(path: &Path, label: &str, cwd: &Path) -> Result<ResolvedDestination> {
    validate_report_path_syntax(path, label)?;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut alias_expansions = 0usize;
    match std::fs::metadata(&abs) {
        Ok(meta) => {
            if meta.is_dir() {
                bail!("{label} path {} is a directory", path.display());
            }
            if let Some(alias) = detect_fd_alias_in_chain(&abs, path, &mut alias_expansions)? {
                let stream = resolve_fd_alias(
                    alias,
                    path,
                    label,
                    #[cfg(unix)]
                    &meta,
                )?;
                return Ok(ResolvedDestination::Direct { path: abs, stream });
            }
            if !meta.file_type().is_file() {
                return Ok(ResolvedDestination::Direct {
                    path: abs,
                    stream: DirectStream::SpecialAppend {
                        #[cfg(unix)]
                        expected_identity: {
                            use std::os::unix::fs::MetadataExt;
                            (meta.dev(), meta.ino())
                        },
                        #[cfg(unix)]
                        expect_fifo: {
                            use std::os::unix::fs::FileTypeExt;
                            meta.file_type().is_fifo()
                        },
                    },
                });
            }
            let canon = std::fs::canonicalize(&abs)
                .with_context(|| format!("failed to resolve {label} path {}", path.display()))?;
            Ok(ResolvedDestination::Regular(canon))
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("failed to inspect {label} path {}", path.display()))
        }
        Err(_) => {
            if detect_fd_alias_in_chain(&abs, path, &mut alias_expansions)?.is_some() {
                bail!(
                    "failed to inspect {label} path {}: file descriptor is not open",
                    path.display()
                );
            }
            let mut expansions = 0usize;
            let resolved =
                resolve_path_preserving_symlinks(&abs, path, label, &mut expansions, true)?;
            match std::fs::metadata(&resolved) {
                Ok(meta) => {
                    if meta.is_dir() {
                        bail!("{label} path {} is a directory", path.display());
                    }
                    if !meta.file_type().is_file() {
                        return Ok(ResolvedDestination::Direct {
                            path: resolved,
                            stream: DirectStream::SpecialAppend {
                                #[cfg(unix)]
                                expected_identity: {
                                    use std::os::unix::fs::MetadataExt;
                                    (meta.dev(), meta.ino())
                                },
                                #[cfg(unix)]
                                expect_fifo: {
                                    use std::os::unix::fs::FileTypeExt;
                                    meta.file_type().is_fifo()
                                },
                            },
                        });
                    }
                    Ok(ResolvedDestination::Regular(resolved))
                }
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err)
                    .with_context(|| format!("failed to inspect {label} path {}", path.display())),
                Err(_) => Ok(ResolvedDestination::Regular(resolved)),
            }
        }
    }
}

fn resolve_path_preserving_symlinks(
    abs: &Path,
    original: &Path,
    label: &str,
    expansions: &mut usize,
    is_final_path: bool,
) -> Result<PathBuf> {
    const MAX_SYMLINK_EXPANSIONS: usize = 40;
    let components: Vec<Component<'_>> = abs.components().collect();
    let mut resolved = PathBuf::new();
    for (idx, &component) in components.iter().enumerate() {
        let is_last = is_final_path && idx + 1 == components.len();
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // `stat(resolved/.)` verifies existence, directory type, AND directory search
                // permission (`+x`) in one check.
                let meta = std::fs::metadata(resolved.join(".")).with_context(|| {
                    format!(
                        "cannot traverse parent directory {} while resolving report output {}",
                        resolved.display(),
                        original.display()
                    )
                })?;
                if !meta.is_dir() {
                    bail!(
                        "{} is not a directory while resolving report output {}",
                        resolved.display(),
                        original.display()
                    );
                }
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                } else if std::fs::symlink_metadata(&resolved)
                    .is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    *expansions += 1;
                    if *expansions > MAX_SYMLINK_EXPANSIONS {
                        bail!(
                            "too many levels of symbolic links while resolving report output {}",
                            original.display()
                        );
                    }
                    let target = std::fs::read_link(&resolved).with_context(|| {
                        format!("failed to read symbolic link {}", resolved.display())
                    })?;
                    if is_last {
                        validate_report_path_syntax(&target, label)?;
                    }
                    let expanded = if target.is_absolute() {
                        target
                    } else {
                        resolved
                            .parent()
                            .map_or_else(|| target.clone(), |parent| parent.join(&target))
                    };
                    resolved = resolve_path_preserving_symlinks(
                        &expanded, original, label, expansions, is_last,
                    )?;
                }
            }
        }
    }
    Ok(resolved)
}

fn paths_refer_to_same_existing_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(lm), Ok(rm)) = (std::fs::metadata(left), std::fs::metadata(right)) {
            return lm.dev() == rm.dev() && lm.ino() == rm.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        if let (Ok(lc), Ok(rc)) = (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
            return lc == rc;
        }
        false
    }
}

#[cfg(unix)]
fn stdio_fd_metadata(fd: std::os::fd::BorrowedFd<'_>) -> Option<std::fs::Metadata> {
    let owned = fd.try_clone_to_owned().ok()?;
    std::fs::File::from(owned).metadata().ok()
}

#[cfg(unix)]
fn resolved_existing_file_identity(dest: &ResolvedDestination) -> Option<(u64, u64)> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    match dest.stream() {
        Some(DirectStream::FdAliasAppend {
            expected_identity,
            is_regular_file,
        }) => is_regular_file.then_some(expected_identity),
        Some(DirectStream::Stdin) => stdio_fd_metadata(std::io::stdin().as_fd())
            .filter(|m| m.file_type().is_file())
            .map(|m| (m.dev(), m.ino())),
        Some(DirectStream::Stdout) => stdio_fd_metadata(std::io::stdout().as_fd())
            .filter(|m| m.file_type().is_file())
            .map(|m| (m.dev(), m.ino())),
        Some(DirectStream::Stderr) => stdio_fd_metadata(std::io::stderr().as_fd())
            .filter(|m| m.file_type().is_file())
            .map(|m| (m.dev(), m.ino())),
        _ => {
            let meta = std::fs::metadata(dest.path()).ok()?;
            meta.file_type()
                .is_file()
                .then_some((meta.dev(), meta.ino()))
        }
    }
}

fn check_distinct_resolved_destinations(
    md_raw: &Path,
    md_dest: &ResolvedDestination,
    js_raw: &Path,
    js_dest: &ResolvedDestination,
) -> Result<()> {
    let same_stream = matches!(
        (md_dest.stream(), js_dest.stream()),
        (Some(DirectStream::Stdin), Some(DirectStream::Stdin))
            | (Some(DirectStream::Stdout), Some(DirectStream::Stdout))
            | (Some(DirectStream::Stderr), Some(DirectStream::Stderr))
    );
    #[cfg(unix)]
    let same_regular_target = resolved_existing_file_identity(md_dest)
        .zip(resolved_existing_file_identity(js_dest))
        .is_some_and(|(a, b)| a == b);
    #[cfg(not(unix))]
    let same_regular_target = false;
    if same_stream
        || same_regular_target
        || md_dest.path() == js_dest.path()
        || paths_refer_to_same_existing_file(md_dest.path(), js_dest.path())
    {
        bail!(
            "--markdown-output ({}) and --json-output ({}) resolve to the same file; pass \
             distinct paths",
            md_raw.display(),
            js_raw.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn check_distinct_from_stdio_with(
    raw: &Path,
    label: &str,
    dest: &ResolvedDestination,
    stdout_meta: Option<&std::fs::Metadata>,
    stderr_meta: Option<&std::fs::Metadata>,
) -> Result<()> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    let dest_id = match dest.stream() {
        Some(DirectStream::FdAliasAppend {
            expected_identity, ..
        }) => expected_identity,
        Some(DirectStream::Stdout) => {
            let Some(m) = stdout_meta else {
                return Ok(());
            };
            (m.dev(), m.ino())
        }
        Some(DirectStream::Stderr) => {
            let Some(m) = stderr_meta else {
                return Ok(());
            };
            (m.dev(), m.ino())
        }
        Some(DirectStream::Stdin) => {
            let Some(m) = stdio_fd_metadata(std::io::stdin().as_fd()) else {
                return Ok(());
            };
            (m.dev(), m.ino())
        }
        _ => {
            let Ok(dest_meta) = std::fs::metadata(dest.path()) else {
                return Ok(());
            };
            (dest_meta.dev(), dest_meta.ino())
        }
    };
    let matches_regular = |stdio_meta: Option<&std::fs::Metadata>| {
        stdio_meta
            .filter(|m| m.file_type().is_file())
            .is_some_and(|m| (m.dev(), m.ino()) == dest_id)
    };
    let matches_stdout = matches_regular(stdout_meta);
    let matches_stderr = matches_regular(stderr_meta);
    if matches_stdout && matches_stderr {
        bail!(
            "{label} ({}) resolves to the same regular file as both stdout and stderr; redirect \
             one stream elsewhere or pass a distinct file path",
            raw.display()
        );
    }
    if matches_stdout && dest.stream() != Some(DirectStream::Stdout) {
        bail!(
            "{label} ({}) resolves to the same regular file as stdout; pass a distinct path or \
             use /dev/stdout",
            raw.display()
        );
    }
    if matches_stderr && dest.stream() != Some(DirectStream::Stderr) {
        bail!(
            "{label} ({}) resolves to the same regular file as stderr; pass a distinct path or \
             use /dev/stderr",
            raw.display()
        );
    }
    Ok(())
}

// Unix checks `(dev, ino)` against stdout/stderr and can return `Err`; non-Unix is a no-op.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn check_distinct_from_stdio(raw: &Path, label: &str, dest: &ResolvedDestination) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let stdout_meta = stdio_fd_metadata(std::io::stdout().as_fd());
        let stderr_meta = stdio_fd_metadata(std::io::stderr().as_fd());
        check_distinct_from_stdio_with(raw, label, dest, stdout_meta.as_ref(), stderr_meta.as_ref())
    }
    #[cfg(not(unix))]
    {
        let _ = (raw, label, dest);
        Ok(())
    }
}

fn check_distinct_report_outputs(
    markdown_output: Option<&Path>,
    json_output: Option<&Path>,
    cwd: &Path,
) -> Result<()> {
    let md_resolved = markdown_output
        .map(|path| resolve_report_destination(path, "--markdown-output", cwd))
        .transpose()?;
    let js_resolved = json_output
        .map(|path| resolve_report_destination(path, "--json-output", cwd))
        .transpose()?;
    if let (Some(md_raw), Some(md_res)) = (markdown_output, md_resolved.as_ref()) {
        check_distinct_from_stdio(md_raw, "--markdown-output", md_res)?;
    }
    if let (Some(js_raw), Some(js_res)) = (json_output, js_resolved.as_ref()) {
        check_distinct_from_stdio(js_raw, "--json-output", js_res)?;
    }
    if let (Some(md_raw), Some(md_res), Some(js_raw), Some(js_res)) = (
        markdown_output,
        md_resolved.as_ref(),
        json_output,
        js_resolved.as_ref(),
    ) {
        check_distinct_resolved_destinations(md_raw, md_res, js_raw, js_res)?;
    }
    Ok(())
}

enum StagedTarget {
    Temp {
        tmp_path: PathBuf,
        #[cfg(unix)]
        staged_file: Option<std::fs::File>,
        staged_identity: BackupIdentity,
        /// Permissions observed on the newly created staging file immediately after `open` before
        /// writing contents; new destinations reconcile back to this mode before and after publish.
        initial_perms: std::fs::Permissions,
        existed: bool,
        /// Keeps the original destination inode open through the publish/rollback transaction on
        /// Unix so the filesystem cannot reuse `(dev, ino)` after an unlink+recreate race.
        #[cfg(unix)]
        _original_file: Option<std::fs::File>,
        expected_identity: Option<BackupIdentity>,
        committed: bool,
    },
    Direct(DirectStream),
}

struct StagedReport<'a> {
    raw_path: &'a Path,
    final_path: PathBuf,
    label: &'a str,
    contents: &'a str,
    target: StagedTarget,
}

impl Drop for StagedReport<'_> {
    fn drop(&mut self) {
        if let StagedTarget::Temp {
            tmp_path,
            staged_identity,
            committed: false,
            ..
        } = &self.target
        {
            if backup_matches(tmp_path, staged_identity) {
                let _ = std::fs::remove_file(tmp_path);
            }
        }
    }
}

enum PublishedIdentity {
    #[cfg(unix)]
    Unix {
        /// Readable open handle to our published inode, keeping `(dev, ino)` pinned against reuse
        /// and allowing exact byte verification even on write-only (`0200`) files.
        file: std::fs::File,
        dev: u64,
        ino: u64,
        bytes: Vec<u8>,
    },
    #[cfg(not(unix))]
    Snapshot(BackupIdentity),
}

#[cfg(unix)]
impl PublishedIdentity {
    fn file_ref(&self) -> &std::fs::File {
        let Self::Unix { file, .. } = self;
        file
    }
}

fn read_file_from_start(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(unix)]
fn matches_published_identity_with(
    path: &Path,
    expected: &mut PublishedIdentity,
    read_fn: impl FnOnce(&mut std::fs::File) -> std::io::Result<Vec<u8>>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let PublishedIdentity::Unix {
        file,
        dev,
        ino,
        bytes,
    } = expected;
    let inspect = || {
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.file_type().is_file()
            && meta.dev() == *dev
            && meta.ino() == *ino
            && u64::try_from(bytes.len()).ok() == Some(meta.len()))
        .then_some((
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.mtime_nsec(),
        ))
    };
    let Some(pre_stamp) = inspect() else {
        return false;
    };
    if read_fn(file).ok().as_deref() != Some(bytes.as_slice()) {
        return false;
    }
    // Re-check pathname identity, length, and nanosecond ctime/mtime after reading the pinned
    // descriptor to catch pathname replacements and equal-length in-place writes that advance the
    // inode timestamps during a large byte verification.
    inspect() == Some(pre_stamp)
}

fn matches_published_identity(path: &Path, expected: &mut PublishedIdentity) -> bool {
    #[cfg(unix)]
    {
        matches_published_identity_with(path, expected, read_file_from_start)
    }
    #[cfg(not(unix))]
    {
        let PublishedIdentity::Snapshot(snapshot) = expected;
        backup_matches(path, snapshot)
    }
}

#[cfg(unix)]
fn inode_matches(path: &Path, expected: (u64, u64)) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && (meta.dev(), meta.ino()) == expected)
}

#[cfg(unix)]
type BackupIdentity = (u64, u64);

#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn clone_backup_identity(expected: &BackupIdentity) -> BackupIdentity {
    *expected
}

#[cfg(unix)]
fn is_unverified_backup(_expected: &BackupIdentity) -> bool {
    false
}

#[cfg(unix)]
fn backup_matches(path: &Path, expected: &BackupIdentity) -> bool {
    inode_matches(path, *expected)
}

#[cfg(not(unix))]
#[derive(Clone)]
enum BackupIdentity {
    Verified {
        len: u64,
        modified: Option<std::time::SystemTime>,
        bytes: Vec<u8>,
    },
    Unverified,
}

#[cfg(not(unix))]
fn clone_backup_identity(expected: &BackupIdentity) -> BackupIdentity {
    expected.clone()
}

#[cfg(not(unix))]
fn is_unverified_backup(expected: &BackupIdentity) -> bool {
    matches!(expected, BackupIdentity::Unverified)
}

#[cfg(not(unix))]
fn capture_existing_open_file_identity(file: &mut std::fs::File) -> BackupIdentity {
    let Ok(meta) = file.metadata() else {
        return BackupIdentity::Unverified;
    };
    let len = meta.len();
    let modified = meta.modified().ok();
    let Ok(bytes) = read_file_from_start(file) else {
        return BackupIdentity::Unverified;
    };
    if u64::try_from(bytes.len()).ok() != Some(len) {
        return BackupIdentity::Unverified;
    }
    let Ok(post) = file.metadata() else {
        return BackupIdentity::Unverified;
    };
    if !post.file_type().is_file() || post.len() != len || post.modified().ok() != modified {
        return BackupIdentity::Unverified;
    }
    BackupIdentity::Verified {
        len,
        modified,
        bytes,
    }
}

#[cfg(not(unix))]
fn capture_open_file_identity(file: &mut std::fs::File) -> BackupIdentity {
    // Flush and explicitly pin LastWriteTime through the open handle before snapshotting so
    // closing a writing handle on Windows cannot defer a timestamp update that would invalidate
    // our own cleanup or publication identity checks.
    let _ = file.flush();
    let _ = file.set_modified(std::time::SystemTime::now());
    capture_existing_open_file_identity(file)
}

#[cfg(not(unix))]
fn matches_open_file_identity(file: &mut std::fs::File, expected: &BackupIdentity) -> bool {
    let BackupIdentity::Verified {
        len,
        modified,
        bytes,
    } = expected
    else {
        return false;
    };
    let inspect = |f: &std::fs::File| {
        let meta = f.metadata().ok()?;
        (meta.file_type().is_file() && meta.len() == *len && meta.modified().ok() == *modified)
            .then_some(())
    };
    inspect(file).is_some()
        && read_file_from_start(file).ok().as_deref() == Some(bytes.as_slice())
        && inspect(file).is_some()
}

#[cfg(all(not(unix), test))]
fn capture_backup_identity(path: &Path, meta: &std::fs::Metadata) -> BackupIdentity {
    let len = meta.len();
    let modified = meta.modified().ok();
    let Ok(bytes) = std::fs::read(path) else {
        return BackupIdentity::Unverified;
    };
    if u64::try_from(bytes.len()).ok() != Some(len) {
        return BackupIdentity::Unverified;
    }
    let Ok(post) = std::fs::symlink_metadata(path) else {
        return BackupIdentity::Unverified;
    };
    if !post.file_type().is_file() || post.len() != len || post.modified().ok() != modified {
        return BackupIdentity::Unverified;
    }
    BackupIdentity::Verified {
        len,
        modified,
        bytes,
    }
}

#[cfg(not(unix))]
fn backup_matches(path: &Path, expected: &BackupIdentity) -> bool {
    let BackupIdentity::Verified {
        len,
        modified,
        bytes,
    } = expected
    else {
        return false;
    };
    let inspect = || {
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.file_type().is_file() && meta.len() == *len && meta.modified().ok() == *modified)
            .then_some(())
    };
    inspect().is_some()
        && std::fs::read(path).ok().as_deref() == Some(bytes.as_slice())
        && inspect().is_some()
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
fn any_inode_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

struct ParkedBackup {
    path: PathBuf,
    /// Pinned `(dev, ino)` on Unix, or verified `(len, modified, bytes)` snapshot on non-Unix;
    /// every commit unlink and rollback restore verifies this identity (never bypassing).
    identity: BackupIdentity,
}

fn apply_staged_permissions(
    file: &std::fs::File,
    perms: std::fs::Permissions,
) -> std::io::Result<()> {
    file.set_permissions(perms)
}

type ApplyPermissionsFn<'a> =
    &'a mut dyn FnMut(&std::fs::File, std::fs::Permissions) -> std::io::Result<()>;

struct PublishOps<'a> {
    noreplace: &'a mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    exchange: &'a mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    apply_permissions: ApplyPermissionsFn<'a>,
}

enum BackupQuarantineFailure {
    /// Backup was not moved into a verified quarantine slot; re-inspect `bak.path` after any undo
    /// put-back completes so recovery notes reflect the final on-disk state.
    BackupUnusable { cause: Option<String> },
    /// Quarantine moved an unverified file into `slot`; keep it preserved rather than renaming an
    /// unverified file back, and re-inspect `slot` after any undo put-back completes.
    UnexpectedSlot { slot: PathBuf },
}

struct PublishedBackup {
    label: String,
    backup_description: &'static str,
    final_path: PathBuf,
    /// Original (or swapped-out) file parked privately until all sibling reports succeed; never
    /// deleted on `Drop` so a failed rollback always preserves the user's file on disk.
    backup: Option<ParkedBackup>,
    published_identity: Option<PublishedIdentity>,
}

impl PublishedBackup {
    /// Finalize publication after all sibling reports succeeded by removing the superseded backup
    /// only after verifying its pinned inode via private quarantine.
    fn commit(mut self, forbidden: &[PathBuf], ops: &mut PublishOps<'_>) {
        let Some(backup) = self.backup.take() else {
            return;
        };
        if !backup_matches(&backup.path, &backup.identity) {
            return;
        }
        if let Ok(Some(slot)) =
            move_to_private_slot(&backup.path, &self.label, forbidden, ops.noreplace)
        {
            if backup_matches(&slot, &backup.identity) {
                let _ = std::fs::remove_file(&slot);
            } else {
                let _ = (ops.noreplace)(&slot, &backup.path);
            }
        }
    }

    /// Roll back this published report without raceable `stat`+`unlink`/`rename` sequences or
    /// exposing the backup to a second concurrent replacement:
    /// - Fast non-mutating checks verify both the backup's identity and whether `final_path` still
    ///   holds our published file.
    /// - Quarantine `final_path` into a private undo slot first (keeping it parked until restore),
    ///   then quarantine and verify the backup immediately before restoring it via
    ///   `RENAME_NOREPLACE`, re-verifying the backup identity both before and after restore.
    ///
    /// Returns an actionable recovery note whenever a preserved file had to be retained on disk or
    /// rollback could not verify restoration cleanly.
    fn rollback(mut self, forbidden: &[PathBuf], ops: &mut PublishOps<'_>) -> Option<String> {
        if let Some(bak) = self.backup.take() {
            return self.rollback_existing(&bak, forbidden, ops);
        }
        self.rollback_new(forbidden, ops)
    }

    fn describe_unmatched_undo(
        &self,
        undo: &Path,
        not_restored_over_final: bool,
        restore_err: Option<&std::io::Error>,
    ) -> String {
        // Re-inspect `undo` right before reporting so a slot that disappeared during verification
        // is reported as disappeared rather than preserved.
        match std::fs::symlink_metadata(undo) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match restore_err {
                Some(re) => format!(
                    "parked {} at {} disappeared concurrently (restore failed: {re})",
                    self.label,
                    undo.display()
                ),
                None => format!(
                    "parked {} at {} disappeared concurrently",
                    self.label,
                    undo.display()
                ),
            },
            Err(err) => match restore_err {
                Some(re) => format!(
                    "could not inspect parked {} at {} ({err}; restore failed: {re})",
                    self.label,
                    undo.display()
                ),
                None => format!(
                    "could not inspect parked {} at {} ({err})",
                    self.label,
                    undo.display()
                ),
            },
            Ok(_) => match (not_restored_over_final, restore_err) {
                (true, Some(re)) => format!(
                    "concurrent {} update preserved at {} (not restored over {}; restore failed: {re})",
                    self.label,
                    undo.display(),
                    self.final_path.display()
                ),
                (true, None) => format!(
                    "concurrent {} update preserved at {} (not restored over {})",
                    self.label,
                    undo.display(),
                    self.final_path.display()
                ),
                (false, Some(re)) => format!(
                    "concurrent {} update preserved at {} (restore failed: {re})",
                    self.label,
                    undo.display()
                ),
                (false, None) => format!(
                    "concurrent {} update preserved at {}",
                    self.label,
                    undo.display()
                ),
            },
        }
    }

    fn describe_backup_state(
        &self,
        path: &Path,
        expected: &BackupIdentity,
        cause: Option<&str>,
    ) -> String {
        match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match cause {
                Some(c) => format!(
                    "cannot restore {} {} because backup at {} disappeared concurrently ({c})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
                None => format!(
                    "cannot restore {} {} because backup at {} disappeared concurrently",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
            },
            Err(err) => match cause {
                Some(c) => format!(
                    "cannot restore {} {} because backup at {} could not be inspected ({err}; {c})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
                None => format!(
                    "cannot restore {} {} because backup at {} could not be inspected ({err})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
            },
            Ok(_) if backup_matches(path, expected) => match cause {
                Some(c) => format!(
                    "{} {} preserved at {} ({c})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
                None => format!(
                    "{} {} preserved at {}",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
            },
            Ok(_) if is_unverified_backup(expected) => match cause {
                Some(c) => format!(
                    "cannot restore {} {} because backup at {} could not be verified ({c})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
                None => format!(
                    "cannot restore {} {} because backup at {} could not be verified",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
            },
            Ok(_) => match cause {
                Some(c) => format!(
                    "cannot restore {} {} because backup at {} was replaced concurrently ({c})",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
                None => format!(
                    "cannot restore {} {} because backup at {} was replaced concurrently",
                    self.backup_description,
                    self.label,
                    path.display()
                ),
            },
        }
    }

    fn describe_unexpected_backup_slot(&self, bak_path: &Path, slot: &Path) -> String {
        match std::fs::symlink_metadata(slot) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
                "cannot restore {} {} because quarantined backup at {} disappeared concurrently",
                self.backup_description,
                self.label,
                slot.display()
            ),
            Err(err) => format!(
                "cannot restore {} {} because backup at {} was replaced concurrently \
                 (could not inspect {}: {err})",
                self.backup_description,
                self.label,
                bak_path.display(),
                slot.display()
            ),
            Ok(_) => format!(
                "cannot restore {} {} because backup at {} was replaced concurrently \
                 (unrelated file preserved at {})",
                self.backup_description,
                self.label,
                bak_path.display(),
                slot.display()
            ),
        }
    }

    fn put_back_undo_slot_with_note(&mut self, undo: &Path, ops: &mut PublishOps<'_>) -> String {
        self.put_back_undo_slot(undo, ops).unwrap_or_else(|| {
            format!(
                "destination {} kept published {}",
                self.final_path.display(),
                self.label
            )
        })
    }

    fn put_back_undo_slot(&mut self, undo: &Path, ops: &mut PublishOps<'_>) -> Option<String> {
        let still_ours = self
            .published_identity
            .as_mut()
            .is_some_and(|exp| matches_published_identity(undo, exp));
        if !still_ours {
            return Some(self.describe_unmatched_undo(undo, true, None));
        }
        match (ops.noreplace)(undo, &self.final_path) {
            Ok(()) => {
                let verified = self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(&self.final_path, exp));
                if verified {
                    None
                } else {
                    Some(format!(
                        "destination {} did not match expected published {} identity after \
                         restoring undo slot",
                        self.final_path.display(),
                        self.label
                    ))
                }
            }
            Err(err) => {
                let still_ours_after = self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(undo, exp));
                if still_ours_after {
                    Some(format!(
                        "published {} preserved at {} (restore failed: {err})",
                        self.label,
                        undo.display()
                    ))
                } else {
                    Some(self.describe_unmatched_undo(undo, true, Some(&err)))
                }
            }
        }
    }

    fn quarantine_verified_backup(
        &self,
        bak: &ParkedBackup,
        forbidden: &[PathBuf],
        ops: &mut PublishOps<'_>,
    ) -> std::result::Result<PathBuf, BackupQuarantineFailure> {
        if !backup_matches(&bak.path, &bak.identity) {
            return Err(BackupQuarantineFailure::BackupUnusable { cause: None });
        }
        match move_to_private_slot(&bak.path, &self.label, forbidden, ops.noreplace) {
            Ok(Some(slot)) => {
                if backup_matches(&slot, &bak.identity) {
                    Ok(slot)
                } else {
                    Err(BackupQuarantineFailure::UnexpectedSlot { slot })
                }
            }
            Ok(None) => Err(BackupQuarantineFailure::BackupUnusable { cause: None }),
            Err(err) => Err(BackupQuarantineFailure::BackupUnusable {
                cause: Some(format!("backup quarantine failed: {err:#}")),
            }),
        }
    }

    fn finalize_undo_slot(&mut self, undo: &Path, allow_remove: bool) -> Option<String> {
        // Revalidate the parked undo slot's identity and exact contents immediately before
        // disposal so concurrent edits through a retained descriptor or inode replacement
        // are preserved rather than silently deleted, and a vanished slot is reported honestly.
        let still_ours = self
            .published_identity
            .as_mut()
            .is_some_and(|exp| matches_published_identity(undo, exp));
        if still_ours && allow_remove {
            let _ = std::fs::remove_file(undo);
            None
        } else if still_ours {
            Some(format!(
                "published {} preserved at {}",
                self.label,
                undo.display()
            ))
        } else {
            Some(self.describe_unmatched_undo(undo, false, None))
        }
    }

    fn describe_failed_restore_backup(
        &self,
        verified_bak: &Path,
        bak_identity: &BackupIdentity,
        restore_err: &std::io::Error,
    ) -> String {
        match std::fs::symlink_metadata(verified_bak) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
                "cannot restore {} {} because quarantined backup at {} disappeared concurrently \
                 (restore failed: {restore_err})",
                self.backup_description,
                self.label,
                verified_bak.display()
            ),
            Err(err) => format!(
                "cannot restore {} {} because quarantined backup at {} could not be inspected \
                 ({err}; restore failed: {restore_err})",
                self.backup_description,
                self.label,
                verified_bak.display()
            ),
            Ok(_) if backup_matches(verified_bak, bak_identity) => format!(
                "{} {} preserved at {} (restore failed: {restore_err})",
                self.backup_description,
                self.label,
                verified_bak.display()
            ),
            Ok(_) if is_unverified_backup(bak_identity) => format!(
                "cannot restore {} {} because quarantined backup at {} could not be verified \
                 (restore failed: {restore_err})",
                self.backup_description,
                self.label,
                verified_bak.display()
            ),
            Ok(_) => format!(
                "cannot restore {} {} because quarantined backup at {} was replaced concurrently \
                 (restore failed: {restore_err})",
                self.backup_description,
                self.label,
                verified_bak.display()
            ),
        }
    }

    fn restore_verified_backup(
        &mut self,
        verified_bak: &Path,
        bak_identity: &BackupIdentity,
        undo_slot: Option<PathBuf>,
        ops: &mut PublishOps<'_>,
    ) -> Option<String> {
        if !backup_matches(verified_bak, bak_identity) {
            let undo_note = undo_slot.map(|undo| self.put_back_undo_slot_with_note(&undo, ops));
            // Inspect `verified_bak` AFTER any undo put-back completes so the note reflects its
            // final on-disk state.
            let mut note = match std::fs::symlink_metadata(verified_bak) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
                    "cannot restore {} {} because quarantined backup at {} disappeared \
                     concurrently",
                    self.backup_description,
                    self.label,
                    verified_bak.display()
                ),
                Err(err) => format!(
                    "cannot restore {} {} because quarantined backup at {} could not be \
                     inspected ({err})",
                    self.backup_description,
                    self.label,
                    verified_bak.display()
                ),
                Ok(_) if is_unverified_backup(bak_identity) => format!(
                    "cannot restore {} {} because quarantined backup at {} could not be verified",
                    self.backup_description,
                    self.label,
                    verified_bak.display()
                ),
                Ok(_) => format!(
                    "cannot restore {} {} because quarantined backup at {} was replaced \
                     concurrently",
                    self.backup_description,
                    self.label,
                    verified_bak.display()
                ),
            };
            if let Some(undo_note) = undo_note {
                note.push_str("; ");
                note.push_str(&undo_note);
            }
            return Some(note);
        }
        let mut notes = Vec::new();
        match (ops.noreplace)(verified_bak, &self.final_path) {
            Ok(()) => {
                let restored_verified = backup_matches(&self.final_path, bak_identity);
                if !restored_verified {
                    notes.push(format!(
                        "rollback destination {} did not match expected {} identity after restore",
                        self.final_path.display(),
                        self.backup_description
                    ));
                }
                if let Some(undo) = undo_slot {
                    if let Some(undo_note) = self.finalize_undo_slot(&undo, restored_verified) {
                        notes.push(undo_note);
                    }
                }
            }
            Err(restore_err) => {
                let undo_note = undo_slot.map(|undo| self.put_back_undo_slot_with_note(&undo, ops));
                // Inspect `verified_bak` AFTER undo put-back completes so a concurrent deletion
                // during put-back never produces a false "preserved at" note.
                notes.push(self.describe_failed_restore_backup(
                    verified_bak,
                    bak_identity,
                    &restore_err,
                ));
                if let Some(undo_note) = undo_note {
                    notes.push(undo_note);
                }
            }
        }
        (!notes.is_empty()).then(|| notes.join("; "))
    }

    fn quarantine_published_target(
        &mut self,
        bak: &ParkedBackup,
        forbidden: &[PathBuf],
        ops: &mut PublishOps<'_>,
    ) -> std::result::Result<Option<PathBuf>, String> {
        match move_to_private_slot(&self.final_path, &self.label, forbidden, ops.noreplace) {
            Ok(Some(slot)) => {
                if self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(&slot, exp))
                {
                    Ok(Some(slot))
                } else {
                    // Never rename an unverified slot back onto `final_path`: a concurrent
                    // replacement of `slot` cannot be distinguished from an update to `final_path`.
                    // Preserve `slot` and inspect `bak` afterward.
                    let slot_note = self.describe_unmatched_undo(&slot, true, None);
                    let bak_note = self.describe_backup_state(&bak.path, &bak.identity, None);
                    Err(format!("{bak_note}; {slot_note}"))
                }
            }
            Ok(None) => Ok(None),
            Err(err) => Err(self.describe_backup_state(
                &bak.path,
                &bak.identity,
                Some(&format!("rollback quarantine failed: {err:#}")),
            )),
        }
    }

    fn rollback_existing(
        &mut self,
        bak: &ParkedBackup,
        forbidden: &[PathBuf],
        ops: &mut PublishOps<'_>,
    ) -> Option<String> {
        let mut target_absent = false;
        match std::fs::symlink_metadata(&self.final_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => target_absent = true,
            Ok(_) => {
                let still_ours = self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(&self.final_path, exp));
                if !still_ours {
                    return Some(self.describe_backup_state(
                        &bak.path,
                        &bak.identity,
                        Some("destination was updated concurrently"),
                    ));
                }
            }
            Err(err) => {
                return Some(self.describe_backup_state(
                    &bak.path,
                    &bak.identity,
                    Some(&format!("rollback inspect failed: {err}")),
                ));
            }
        }
        if !backup_matches(&bak.path, &bak.identity) {
            let note = self.describe_backup_state(&bak.path, &bak.identity, None);
            return Some(format!(
                "{note}; destination {} was left untouched",
                self.final_path.display()
            ));
        }

        let undo_slot = if target_absent {
            None
        } else {
            match self.quarantine_published_target(bak, forbidden, ops) {
                Ok(slot) => slot,
                Err(note) => return Some(note),
            }
        };

        let verified_bak = match self.quarantine_verified_backup(bak, forbidden, ops) {
            Ok(path) => path,
            Err(failure) => {
                let undo_note = undo_slot.map(|undo| self.put_back_undo_slot_with_note(&undo, ops));
                // Re-inspect the backup/slot AFTER undo put-back completes so a concurrent
                // deletion during put-back never produces a false "preserved at" note.
                let mut note = match failure {
                    BackupQuarantineFailure::BackupUnusable { cause } => {
                        self.describe_backup_state(&bak.path, &bak.identity, cause.as_deref())
                    }
                    BackupQuarantineFailure::UnexpectedSlot { slot } => {
                        self.describe_unexpected_backup_slot(&bak.path, &slot)
                    }
                };
                if let Some(undo_note) = undo_note {
                    note.push_str("; ");
                    note.push_str(&undo_note);
                }
                return Some(note);
            }
        };

        self.restore_verified_backup(&verified_bak, &bak.identity, undo_slot, ops)
    }

    fn rollback_new(&mut self, forbidden: &[PathBuf], ops: &mut PublishOps<'_>) -> Option<String> {
        match std::fs::symlink_metadata(&self.final_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Ok(_) => {
                let still_ours = self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(&self.final_path, exp));
                if !still_ours {
                    return None;
                }
            }
            Err(err) => {
                return Some(format!(
                    "could not roll back newly published {} at {} ({err})",
                    self.label,
                    self.final_path.display()
                ));
            }
        }
        match move_to_private_slot(&self.final_path, &self.label, forbidden, ops.noreplace) {
            Ok(None) => None,
            Ok(Some(undo_slot)) => {
                if self
                    .published_identity
                    .as_mut()
                    .is_some_and(|exp| matches_published_identity(&undo_slot, exp))
                {
                    let _ = std::fs::remove_file(&undo_slot);
                    return None;
                }
                // Never rename an unverified slot back onto `final_path`; preserve it and surface a
                // recovery note so an unrelated replacement cannot silently become the destination.
                Some(self.describe_unmatched_undo(&undo_slot, true, None))
            }
            Err(err) => Some(format!(
                "could not roll back newly published {} at {} ({err:#})",
                self.label,
                self.final_path.display()
            )),
        }
    }
}

fn path_collides_with_forbidden(candidate: &Path, forbidden: &[PathBuf]) -> bool {
    let cand_parent = candidate.parent();
    let cand_name = candidate.file_name().and_then(|n| n.to_str());
    forbidden.iter().any(|reserved| {
        reserved.ancestors().any(|anc| {
            anc == candidate
                || (cand_parent.is_some()
                    && anc.parent() == cand_parent
                    && cand_name.is_some_and(|cn| {
                        anc.file_name()
                            .and_then(|rn| rn.to_str())
                            .is_some_and(|rn| rn.eq_ignore_ascii_case(cn))
                    }))
        })
    })
}

struct StagedTemp {
    tmp_path: PathBuf,
    initial_perms: std::fs::Permissions,
    #[cfg(unix)]
    file: std::fs::File,
    identity: BackupIdentity,
}

fn cleanup_staged_temp(
    #[cfg(unix)] file: std::fs::File,
    #[cfg(not(unix))] mut file: std::fs::File,
    candidate: &Path,
    #[cfg(unix)] identity: (u64, u64),
) {
    #[cfg(unix)]
    {
        // Keep `file` open through the identity check and unlink so the filesystem cannot reuse
        // `(dev, ino)` between close and removal.
        if inode_matches(candidate, identity) {
            let _ = std::fs::remove_file(candidate);
        }
        drop(file);
    }
    #[cfg(not(unix))]
    {
        // Snapshot our own open handle's identity before closing so an unrelated replacement at
        // `candidate` is never deleted after close.
        let identity = capture_open_file_identity(&mut file);
        drop(file);
        if backup_matches(candidate, &identity) {
            let _ = std::fs::remove_file(candidate);
        }
    }
}

fn create_staged_temp_file_with(
    parent: &Path,
    label: &str,
    existing_perms: Option<&std::fs::Permissions>,
    forbidden: &[PathBuf],
    write_fn: &mut dyn FnMut(&mut std::fs::File, &Path) -> std::io::Result<()>,
) -> Result<StagedTemp> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = REPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".gnr8-report-tmp-{pid}-{seq}"));
        if path_collides_with_forbidden(&candidate, forbidden) {
            continue;
        }
        let mut options = std::fs::OpenOptions::new();
        // Open `O_RDWR | O_CREAT | O_EXCL` so the kept handle remains readable on Unix even after
        // `fchmod` applies a write-only mode like `0200`.
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        if let Some(perms) = existing_perms {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(perms.mode() & 0o777);
        }
        match options.open(&candidate) {
            Ok(mut file) => {
                // Capture `(dev, ino)` and creation permissions immediately after `open` — before
                // writing contents — so a concurrent `chmod` during `write_all` cannot widen
                // `initial_perms` and any error-path cleanup verifies our inode before unlinking.
                let open_meta = match file.metadata() {
                    Ok(meta) => meta,
                    Err(err) => {
                        drop(file);
                        return Err(err).with_context(|| {
                            format!(
                                "failed to inspect staging file for {label} at {}",
                                candidate.display()
                            )
                        });
                    }
                };
                #[cfg(unix)]
                let identity = {
                    use std::os::unix::fs::MetadataExt;
                    (open_meta.dev(), open_meta.ino())
                };
                let initial_perms = existing_perms
                    .cloned()
                    .unwrap_or_else(|| open_meta.permissions());
                if let Some(perms) = existing_perms {
                    if let Err(err) = file.set_permissions(perms.clone()) {
                        cleanup_staged_temp(
                            file,
                            &candidate,
                            #[cfg(unix)]
                            identity,
                        );
                        return Err(err).with_context(|| {
                            format!(
                                "failed to preserve permissions for {label} at {}",
                                candidate.display()
                            )
                        });
                    }
                }
                if let Err(err) = write_fn(&mut file, &candidate) {
                    cleanup_staged_temp(
                        file,
                        &candidate,
                        #[cfg(unix)]
                        identity,
                    );
                    return Err(err).with_context(|| {
                        format!("failed to stage {label} at {}", candidate.display())
                    });
                }
                #[cfg(unix)]
                return Ok(StagedTemp {
                    tmp_path: candidate,
                    initial_perms,
                    file,
                    identity,
                });
                #[cfg(not(unix))]
                {
                    let identity = capture_open_file_identity(&mut file);
                    drop(file);
                    return Ok(StagedTemp {
                        tmp_path: candidate,
                        initial_perms,
                        identity,
                    });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to create staging file for {label} in {}",
                        parent.display()
                    )
                });
            }
        }
    }
    bail!(
        "failed to allocate a unique staging file for {label} in {}",
        parent.display()
    )
}

fn create_staged_temp_file(
    parent: &Path,
    label: &str,
    contents: &str,
    existing_perms: Option<&std::fs::Permissions>,
    forbidden: &[PathBuf],
) -> Result<StagedTemp> {
    create_staged_temp_file_with(parent, label, existing_perms, forbidden, &mut |file, _| {
        file.write_all(contents.as_bytes())
            .and_then(|()| file.flush())
    })
}

fn is_atomic_rename_unsupported(err: &std::io::Error) -> bool {
    let kind_unsupported = matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
    );
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::io::Errno;
        kind_unsupported
            || Errno::from_io_error(err).is_some_and(|code| {
                code == Errno::INVAL
                    || code == Errno::NOSYS
                    || code == Errno::OPNOTSUPP
                    || code == Errno::NOTSUP
            })
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        kind_unsupported
    }
}

fn format_publish_error_detail(err: &std::io::Error, expect_absent: bool) -> &'static str {
    if expect_absent && err.kind() == std::io::ErrorKind::AlreadyExists {
        " (destination appeared concurrently before publication)"
    } else if is_atomic_rename_unsupported(err) {
        " (report publication requires a filesystem that supports atomic no-replace/exchange \
         renames, such as local ext4, xfs, btrfs, tmpfs, APFS, or NTFS; write to a local \
         directory or stdout, or place RUNNER_TEMP on a local filesystem in CI)"
    } else {
        ""
    }
}

fn rename_noreplace_path(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            from,
            rustix::fs::CWD,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(windows)]
    {
        atomicwrites::move_atomic(from, to)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
    {
        let _ = (from, to);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic no-replace rename is not supported on this platform",
        ))
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn rename_exchange_path(left: &Path, right: &Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        left,
        rustix::fs::CWD,
        right,
        rustix::fs::RenameFlags::EXCHANGE,
    )
    .map_err(std::io::Error::from)
}

fn move_to_private_slot(
    source: &Path,
    label: &str,
    forbidden: &[PathBuf],
    noreplace: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<Option<PathBuf>> {
    let parent = source.parent().ok_or_else(|| {
        anyhow::anyhow!("{label} path {} has no parent directory", source.display())
    })?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = REPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".gnr8-report-bak-{pid}-{seq}"));
        if path_collides_with_forbidden(&candidate, forbidden) {
            continue;
        }
        match noreplace(source, &candidate) {
            Ok(()) => return Ok(Some(candidate)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                let detail = format_publish_error_detail(&err, false);
                return Err(err).with_context(|| {
                    format!(
                        "failed to quarantine {label} at {}{detail}",
                        candidate.display()
                    )
                });
            }
        }
    }
    bail!(
        "failed to allocate a unique quarantine slot for {label} in {}",
        parent.display()
    )
}

#[cfg(unix)]
fn write_duplicated_stdio(
    fd: std::os::fd::BorrowedFd<'_>,
    path: &Path,
    label: &str,
    contents: &str,
) -> Result<()> {
    // Writing through a duplicated `File` shares the kernel open file description (preserving file
    // offset, O_APPEND, and inode) without `std::io::Stdout`/`Stderr`'s silent EBADF swallowing.
    let owned = fd
        .try_clone_to_owned()
        .with_context(|| format!("failed to access {label} at {}", path.display()))?;
    let mut file = std::fs::File::from(owned);
    file.write_all(contents.as_bytes())
        .and_then(|()| file.flush())
        .with_context(|| format!("failed to write {label} to {}", path.display()))
}

#[cfg(unix)]
fn open_append_file(
    path: &Path,
    label: &str,
    allow_fifo_block: bool,
    expected_identity: (u64, u64),
) -> Result<std::fs::File> {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    let mut flags = OFlags::WRONLY | OFlags::APPEND | OFlags::CLOEXEC;
    if !allow_fifo_block {
        flags |= OFlags::NONBLOCK;
    }
    match openat(CWD, path, flags, Mode::empty()) {
        Ok(fd) => Ok(std::fs::File::from(fd)),
        Err(rustix::io::Errno::NXIO) if !allow_fifo_block => {
            use std::os::unix::fs::MetadataExt;
            // Only report concurrent replacement if re-stat confirms `(dev, ino)` changed;
            // otherwise surface the genuine OS `ENXIO` error (e.g. a Unix socket, `/dev/tty` with
            // no controlling terminal, or an unchanged FIFO fd alias whose reader disconnected).
            let replaced = std::fs::metadata(path)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) != expected_identity);
            if replaced {
                bail!(
                    "{label} target {} was replaced concurrently before writing",
                    path.display()
                );
            }
            Err(std::io::Error::from(rustix::io::Errno::NXIO))
                .with_context(|| format!("failed to open {label} at {}", path.display()))
        }
        Err(err) => Err(std::io::Error::from(err))
            .with_context(|| format!("failed to open {label} at {}", path.display())),
    }
}

/// On non-Linux Unix targets (Apple, FreeBSD), opening `/dev/fd/N` duplicates the caller's open
/// file description and ignores `O_APPEND`. Verify `O_APPEND` is already set on regular-file
/// descriptors before writing so existing file bytes are never overwritten.
#[cfg(any(all(unix, not(target_os = "linux")), all(unix, test)))]
fn ensure_fd_alias_append_mode(file: &std::fs::File, path: &Path, label: &str) -> Result<()> {
    use rustix::fs::{fcntl_getfl, OFlags};
    let flags = fcntl_getfl(file)
        .map_err(std::io::Error::from)
        .with_context(|| {
            format!(
                "failed to inspect descriptor flags for {label} at {}",
                path.display()
            )
        })?;
    if !flags.contains(OFlags::APPEND) {
        bail!(
            "{label} target {} duplicates a non-append regular-file descriptor; open it in append \
             mode (e.g. `>>`) or pass a file path directly",
            path.display()
        );
    }
    Ok(())
}

fn write_verified_append_path(
    path: &Path,
    label: &str,
    contents: &str,
    require_non_regular: bool,
    #[cfg(unix)] expected_identity: (u64, u64),
    #[cfg(unix)] allow_fifo_block: bool,
) -> Result<()> {
    #[cfg(unix)]
    if allow_fifo_block {
        use std::os::unix::fs::MetadataExt;
        let pre = std::fs::metadata(path)
            .with_context(|| format!("failed to inspect {label} at {}", path.display()))?;
        if require_non_regular && pre.file_type().is_file() {
            bail!(
                "{label} target {} changed from a special file to a regular file before writing",
                path.display()
            );
        }
        if (pre.dev(), pre.ino()) != expected_identity {
            bail!(
                "{label} target {} was replaced concurrently before writing",
                path.display()
            );
        }
    }
    #[cfg(unix)]
    let mut file = open_append_file(path, label, allow_fifo_block, expected_identity)?;
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open {label} at {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {label} at {}", path.display()))?;
    if require_non_regular && meta.file_type().is_file() {
        bail!(
            "{label} target {} changed from a special file to a regular file before writing",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != expected_identity {
            bail!(
                "{label} target {} was replaced concurrently before writing",
                path.display()
            );
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    if !require_non_regular && meta.file_type().is_file() {
        ensure_fd_alias_append_mode(&file, path, label)?;
    }
    // Restore blocking mode on fresh open file descriptions after verifying identity so large
    // writes to pipes or terminals never fail mid-report with `EAGAIN`. On non-Linux Unix targets,
    // skip `FdAliasAppend` (`!require_non_regular`) because opening `/dev/fd/N` duplicates the
    // caller's shared file description; `SpecialAppend` (`require_non_regular`) is always a fresh
    // open.
    #[cfg(unix)]
    if !allow_fifo_block && (cfg!(target_os = "linux") || require_non_regular) {
        use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
        let flags = fcntl_getfl(&file)
            .map_err(std::io::Error::from)
            .with_context(|| {
                format!(
                    "failed to inspect descriptor flags for {label} at {}",
                    path.display()
                )
            })?;
        if flags.contains(OFlags::NONBLOCK) {
            fcntl_setfl(&file, flags & !OFlags::NONBLOCK)
                .map_err(std::io::Error::from)
                .with_context(|| {
                    format!(
                        "failed to restore blocking mode for {label} at {}",
                        path.display()
                    )
                })?;
        }
    }
    file.write_all(contents.as_bytes())
        .and_then(|()| file.flush())
        .with_context(|| format!("failed to write {label} to {}", path.display()))
}

fn write_direct_report(
    path: &Path,
    stream: DirectStream,
    label: &str,
    contents: &str,
) -> Result<()> {
    match stream {
        DirectStream::Stdin => {
            #[cfg(unix)]
            {
                use std::os::fd::AsFd;
                write_duplicated_stdio(std::io::stdin().as_fd(), path, label, contents)
            }
            #[cfg(not(unix))]
            {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .with_context(|| format!("failed to open {label} at {}", path.display()))?;
                file.write_all(contents.as_bytes())
                    .and_then(|()| file.flush())
                    .with_context(|| format!("failed to write {label} to {}", path.display()))
            }
        }
        DirectStream::Stdout => {
            let _ = std::io::stdout().flush();
            #[cfg(unix)]
            {
                use std::os::fd::AsFd;
                write_duplicated_stdio(std::io::stdout().as_fd(), path, label, contents)
            }
            #[cfg(not(unix))]
            {
                let mut out = std::io::stdout().lock();
                out.write_all(contents.as_bytes())
                    .and_then(|()| out.flush())
                    .with_context(|| format!("failed to write {label} to {}", path.display()))
            }
        }
        DirectStream::Stderr => {
            let _ = std::io::stderr().flush();
            #[cfg(unix)]
            {
                use std::os::fd::AsFd;
                write_duplicated_stdio(std::io::stderr().as_fd(), path, label, contents)
            }
            #[cfg(not(unix))]
            {
                let mut err = std::io::stderr().lock();
                err.write_all(contents.as_bytes())
                    .and_then(|()| err.flush())
                    .with_context(|| format!("failed to write {label} to {}", path.display()))
            }
        }
        DirectStream::FdAliasAppend {
            #[cfg(unix)]
            expected_identity,
            ..
        } => write_verified_append_path(
            path,
            label,
            contents,
            false,
            #[cfg(unix)]
            expected_identity,
            #[cfg(unix)]
            false,
        ),
        DirectStream::SpecialAppend {
            #[cfg(unix)]
            expected_identity,
            #[cfg(unix)]
            expect_fifo,
        } => write_verified_append_path(
            path,
            label,
            contents,
            true,
            #[cfg(unix)]
            expected_identity,
            #[cfg(unix)]
            expect_fifo,
        ),
    }
}

fn directory_is_case_insensitive(staged_tmp: &Path) -> bool {
    let Some(name) = staged_tmp.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let upper = name.to_ascii_uppercase();
    if upper == name {
        return false;
    }
    let probe = staged_tmp.with_file_name(upper);
    std::fs::symlink_metadata(probe).is_ok()
}

fn verify_staged_report_pair(staged: &[StagedReport<'_>], cwd: &Path) -> Result<()> {
    let [first, second] = staged else {
        return Ok(());
    };
    let first_resolved = resolve_report_destination(first.raw_path, first.label, cwd)?;
    let second_resolved = resolve_report_destination(second.raw_path, second.label, cwd)?;
    check_distinct_resolved_destinations(
        first.raw_path,
        &first_resolved,
        second.raw_path,
        &second_resolved,
    )?;
    // Detect case-only collisions between two not-yet-existing siblings on case-insensitive
    // filesystems using the already-staged temp file before publishing either report.
    if let (
        StagedTarget::Temp { tmp_path, .. },
        StagedTarget::Temp { .. },
        Some(parent_a),
        Some(parent_b),
        Some(name_a),
        Some(name_b),
    ) = (
        &first.target,
        &second.target,
        first_resolved.path().parent(),
        second_resolved.path().parent(),
        first_resolved.path().file_name().and_then(|n| n.to_str()),
        second_resolved.path().file_name().and_then(|n| n.to_str()),
    ) {
        if parent_a == parent_b
            && name_a != name_b
            && name_a.to_lowercase() == name_b.to_lowercase()
            && directory_is_case_insensitive(tmp_path)
        {
            bail!(
                "{} ({}) and {} ({}) resolve to the same file on a case-insensitive filesystem; \
                 pass distinct paths",
                first.label,
                first.raw_path.display(),
                second.label,
                second.raw_path.display()
            );
        }
    }
    Ok(())
}

fn open_existing_regular_for_write(
    path: &Path,
    raw_path: &Path,
    label: &str,
) -> Result<(std::fs::File, std::fs::Metadata)> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    let file = {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        let fd = openat(
            CWD,
            path,
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)
        .with_context(|| {
            format!(
                "failed to open {label} target {} for writing",
                raw_path.display()
            )
        })?;
        std::fs::File::from(fd)
    };
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    let file = {
        let pre = std::fs::symlink_metadata(path).with_context(|| {
            format!(
                "{label} target {} changed before publication",
                raw_path.display()
            )
        })?;
        if !pre.file_type().is_file() {
            bail!(
                "{label} target {} is no longer a regular file",
                raw_path.display()
            );
        }
        std::fs::OpenOptions::new()
            .read(cfg!(not(unix)))
            .write(true)
            .open(path)
            .with_context(|| {
                format!(
                    "failed to open {label} target {} for writing",
                    raw_path.display()
                )
            })?
    };
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {label} target {}", raw_path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "{label} target {} is no longer a regular file",
            raw_path.display()
        );
    }
    Ok((file, meta))
}

fn stage_one_report<'a>(
    raw_path: &'a Path,
    label: &'a str,
    contents: &'a str,
    dest: ResolvedDestination,
    forbidden: &[PathBuf],
) -> Result<StagedReport<'a>> {
    match dest {
        ResolvedDestination::Direct {
            path: final_path,
            stream,
        } => Ok(StagedReport {
            raw_path,
            final_path,
            label,
            contents,
            target: StagedTarget::Direct(stream),
        }),
        ResolvedDestination::Regular(final_path) => {
            let (existing_perms, expected_identity, original_file) =
                match std::fs::symlink_metadata(&final_path) {
                    Ok(_) => {
                        // Verify writability against the kernel's actual permission rules (refusing
                        // read-only files like `0444`) without truncating, and keep the handle open
                        // on Unix so the kernel cannot reuse `(dev, ino)` before publication.
                        let (orig_file, meta) =
                            open_existing_regular_for_write(&final_path, raw_path, label)?;
                        #[cfg(unix)]
                        let (identity, kept_orig) = {
                            use std::os::unix::fs::MetadataExt;
                            (Some((meta.dev(), meta.ino())), Some(orig_file))
                        };
                        #[cfg(not(unix))]
                        let (identity, kept_orig) = {
                            let mut orig_file = orig_file;
                            let id = capture_existing_open_file_identity(&mut orig_file);
                            drop(orig_file);
                            (Some(id), None::<std::fs::File>)
                        };
                        (Some(meta.permissions()), identity, kept_orig)
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => (None, None, None),
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("failed to inspect {label} target {}", raw_path.display())
                        });
                    }
                };
            #[cfg(not(unix))]
            let _ = original_file;
            let parent = final_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{label} path {} has no parent directory",
                        raw_path.display()
                    )
                })?;
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create parent directory {} for {label}",
                    parent.display()
                )
            })?;
            let staged_temp = create_staged_temp_file(
                parent,
                label,
                contents,
                existing_perms.as_ref(),
                forbidden,
            )?;
            let existed = existing_perms.is_some();
            Ok(StagedReport {
                raw_path,
                final_path,
                label,
                contents,
                target: StagedTarget::Temp {
                    tmp_path: staged_temp.tmp_path,
                    #[cfg(unix)]
                    staged_file: Some(staged_temp.file),
                    staged_identity: staged_temp.identity,
                    initial_perms: staged_temp.initial_perms,
                    existed,
                    #[cfg(unix)]
                    _original_file: original_file,
                    expected_identity,
                    committed: false,
                },
            })
        }
    }
}

/// Stage regular report files before replacing any destination, write special/fd destinations
/// first without truncation, and roll back earlier renames if a later rename fails so a write
/// error never truncates an existing report or leaves a sibling regular report behind.
fn write_report_files(reports: &[(&Path, &str, &str)], cwd: &Path) -> Result<()> {
    if reports.is_empty() {
        return Ok(());
    }
    let mut resolved_reports: Vec<(&Path, &str, &str, ResolvedDestination)> =
        Vec::with_capacity(reports.len());
    for &(raw_path, label, contents) in reports {
        let dest = resolve_report_destination(raw_path, label, cwd)?;
        check_distinct_from_stdio(raw_path, label, &dest)?;
        resolved_reports.push((raw_path, label, contents, dest));
    }
    if let [first, second] = resolved_reports.as_slice() {
        check_distinct_resolved_destinations(first.0, &first.3, second.0, &second.3)?;
    }
    let forbidden: Vec<PathBuf> = resolved_reports
        .iter()
        .map(|(_, _, _, dest)| dest.path().to_path_buf())
        .collect();

    let mut staged: Vec<StagedReport<'_>> = Vec::with_capacity(resolved_reports.len());
    for (raw_path, label, contents, dest) in resolved_reports {
        staged.push(stage_one_report(
            raw_path, label, contents, dest, &forbidden,
        )?);
    }
    verify_staged_report_pair(&staged, cwd)?;

    // Write special/fd destinations (pipes, `/dev/stdout`, `/dev/stderr`, `/dev/null`, `/dev/full`)
    // before renaming any regular file so a failing write never mutates a sibling regular report.
    for entry in &staged {
        if let StagedTarget::Direct(stream) = entry.target {
            write_direct_report(&entry.final_path, stream, entry.label, entry.contents)?;
        }
    }

    let mut noreplace = rename_noreplace_path;
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    let mut exchange = rename_exchange_path;
    let mut apply_permissions = apply_staged_permissions;
    let mut ops = PublishOps {
        noreplace: &mut noreplace,
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        exchange: &mut exchange,
        apply_permissions: &mut apply_permissions,
    };
    publish_staged_reports_with(&mut staged, &forbidden, &mut ops)
}

fn validate_existing_file(
    path: &Path,
    raw_path: &Path,
    label: &str,
    expected_identity: &BackupIdentity,
) -> Result<std::fs::Metadata> {
    let (file, meta) = open_existing_regular_for_write(path, raw_path, label)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != *expected_identity {
            bail!(
                "{label} target {} was replaced concurrently before publication",
                raw_path.display()
            );
        }
        drop(file);
    }
    #[cfg(not(unix))]
    {
        if is_unverified_backup(expected_identity) {
            drop(file);
            bail!(
                "{label} target {} could not be verified before publication",
                raw_path.display()
            );
        }
        let mut file = file;
        if !matches_open_file_identity(&mut file, expected_identity) {
            drop(file);
            bail!(
                "{label} target {} was replaced concurrently before publication",
                raw_path.display()
            );
        }
        drop(file);
    }
    Ok(meta)
}

#[cfg(unix)]
fn verify_staged_temp_intact(
    tmp_path: &Path,
    staged_file: &mut std::fs::File,
    staged_identity: (u64, u64),
    expected_contents: &str,
    label: &str,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(tmp_path).with_context(|| {
        format!(
            "{label} staging file {} changed before publication",
            tmp_path.display()
        )
    })?;
    if !meta.file_type().is_file() || (meta.dev(), meta.ino()) != staged_identity {
        bail!(
            "{label} staging file {} was replaced concurrently before publication",
            tmp_path.display()
        );
    }
    let actual = read_file_from_start(staged_file).with_context(|| {
        format!(
            "failed to verify {label} staging file {} before publication",
            tmp_path.display()
        )
    })?;
    if actual != expected_contents.as_bytes() {
        bail!(
            "{label} staging file {} was modified concurrently before publication",
            tmp_path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
fn sync_verified_staged_permissions_non_unix(
    desired: std::fs::Permissions,
    path: &Path,
    staged_identity: &BackupIdentity,
    expected_contents: &str,
    label: &str,
    raw_path: &Path,
    stage_desc: &str,
    phase: &str,
    apply_permissions: ApplyPermissionsFn<'_>,
) -> Result<()> {
    if is_unverified_backup(staged_identity) {
        bail!(
            "{label} {stage_desc} {} could not be verified {phase}",
            path.display()
        );
    }
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("{label} {stage_desc} {} changed {phase}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "{label} {stage_desc} {} was replaced concurrently {phase}",
            path.display()
        );
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| {
            format!(
                "failed to verify {label} {stage_desc} {} {phase}",
                path.display()
            )
        })?;
    if !matches_open_file_identity(&mut file, staged_identity) {
        bail!(
            "{label} {stage_desc} {} was replaced concurrently {phase}",
            path.display()
        );
    }
    let actual = read_file_from_start(&mut file).with_context(|| {
        format!(
            "failed to verify {label} {stage_desc} {} {phase}",
            path.display()
        )
    })?;
    if actual != expected_contents.as_bytes() {
        bail!(
            "{label} {stage_desc} {} was modified concurrently {phase}",
            path.display()
        );
    }
    sync_staged_permissions(desired, &file, label, raw_path, apply_permissions)
}

fn rollback_published_with_notes(
    published: &mut Vec<PublishedBackup>,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Vec<String> {
    let mut notes = Vec::new();
    for prior in published.drain(..).rev() {
        if let Some(note) = prior.rollback(forbidden, ops) {
            notes.push(note);
        }
    }
    notes
}

fn attach_recovery_notes(err: anyhow::Error, notes: &[String]) -> anyhow::Error {
    if notes.is_empty() {
        err
    } else {
        err.context(format!("recovery notes: {}", notes.join("; ")))
    }
}

fn sync_staged_permissions(
    desired: std::fs::Permissions,
    file: &std::fs::File,
    label: &str,
    raw_path: &Path,
    apply_permissions: ApplyPermissionsFn<'_>,
) -> Result<()> {
    // Always inspect and update permissions through the verified open handle (never by pathname)
    // so concurrent `chmod` is reconciled without ever touching an unrelated replacement.
    let current = file
        .metadata()
        .with_context(|| {
            format!(
                "failed to inspect permissions for {label} at {}",
                raw_path.display()
            )
        })?
        .permissions();
    if current != desired {
        apply_permissions(file, desired).with_context(|| {
            format!(
                "failed to preserve permissions for {label} at {}",
                raw_path.display()
            )
        })?;
    }
    Ok(())
}

fn prepare_existing_publish(
    entry: &mut StagedReport<'_>,
    apply_permissions: ApplyPermissionsFn<'_>,
) -> Result<()> {
    let StagedTarget::Temp {
        tmp_path,
        #[cfg(unix)]
        staged_file,
        staged_identity,
        expected_identity,
        ..
    } = &mut entry.target
    else {
        bail!("internal error: expected staged temp target");
    };
    let Some(expected_identity) = expected_identity.as_ref() else {
        bail!("internal error: existing report missing original identity");
    };
    let pre_meta = validate_existing_file(
        &entry.final_path,
        entry.raw_path,
        entry.label,
        expected_identity,
    )?;
    #[cfg(unix)]
    {
        let Some(file_ref) = staged_file.as_mut() else {
            bail!("internal error: missing staged temp file handle");
        };
        sync_staged_permissions(
            pre_meta.permissions(),
            file_ref,
            entry.label,
            entry.raw_path,
            apply_permissions,
        )?;
        verify_staged_temp_intact(
            tmp_path,
            file_ref,
            *staged_identity,
            entry.contents,
            entry.label,
        )
    }
    #[cfg(not(unix))]
    sync_verified_staged_permissions_non_unix(
        pre_meta.permissions(),
        tmp_path.as_path(),
        staged_identity,
        entry.contents,
        entry.label,
        entry.raw_path,
        "staging file",
        "before publication",
        apply_permissions,
    )
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn rollback_invalid_exchange(
    tmp_path: &Path,
    final_path: &Path,
    label: &str,
    expected_identity: (u64, u64),
    published_identity: PublishedIdentity,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Vec<String> {
    // Only restore `tmp_path` into `final_path` when `tmp_path` still names our verified pinned
    // original inode (e.g. same-inode `chmod 0444`). Any different inode at `tmp_path` cannot be
    // distinguished on POSIX between a pre-exchange destination replacement and a post-exchange
    // backup replacement, so preserve `tmp_path` untouched and refuse to install it over
    // `final_path`.
    if inode_matches(tmp_path, expected_identity) {
        let guard = PublishedBackup {
            label: label.to_string(),
            backup_description: "original",
            final_path: final_path.to_path_buf(),
            backup: Some(ParkedBackup {
                path: tmp_path.to_path_buf(),
                identity: expected_identity,
            }),
            published_identity: Some(published_identity),
        };
        guard.rollback(forbidden, ops).into_iter().collect()
    } else if std::fs::symlink_metadata(tmp_path).is_ok() {
        vec![format!(
            "unverified file at {} was preserved rather than restored over {} \
             (destination or backup changed concurrently before or after exchange)",
            tmp_path.display(),
            final_path.display()
        )]
    } else {
        vec![format!(
            "cannot restore original {label} because backup at {} disappeared concurrently; \
             destination {} was left untouched",
            tmp_path.display(),
            final_path.display()
        )]
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn publish_existing_entry(
    entry: &mut StagedReport<'_>,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Result<PublishedBackup> {
    prepare_existing_publish(entry, ops.apply_permissions)?;
    let StagedTarget::Temp {
        tmp_path,
        staged_file,
        staged_identity,
        expected_identity,
        committed,
        ..
    } = &mut entry.target
    else {
        bail!("internal error: expected staged temp target");
    };
    let Some(expected_identity) = *expected_identity else {
        bail!("internal error: existing report missing original identity");
    };
    // Single-syscall atomic exchange: `final_path` is never absent, and the exact file that was at
    // `final_path` lands privately at `tmp_path` for race-free post-exchange validation & rollback.
    if let Err(err) = (ops.exchange)(tmp_path, &entry.final_path) {
        let detail = format_publish_error_detail(&err, false);
        return Err(err).with_context(|| {
            format!(
                "failed to publish {} to {}{detail}",
                entry.label,
                entry.raw_path.display()
            )
        });
    }
    // `tmp_path` now holds the user's original file, never delete it on `StagedReport::drop`.
    *committed = true;
    let published_identity =
        take_published_identity(staged_file, *staged_identity, entry.contents)?;
    let post_meta =
        match validate_existing_file(tmp_path, entry.raw_path, entry.label, &expected_identity) {
            Ok(meta) => meta,
            Err(err) => {
                let notes = rollback_invalid_exchange(
                    tmp_path,
                    &entry.final_path,
                    entry.label,
                    expected_identity,
                    published_identity,
                    forbidden,
                    ops,
                );
                return Err(attach_recovery_notes(err, &notes));
            }
        };
    let backup_identity = {
        use std::os::unix::fs::MetadataExt;
        (post_meta.dev(), post_meta.ino())
    };
    let mut guard = PublishedBackup {
        label: entry.label.to_string(),
        backup_description: "original",
        final_path: entry.final_path.clone(),
        backup: Some(ParkedBackup {
            path: tmp_path.clone(),
            identity: backup_identity,
        }),
        published_identity: Some(published_identity),
    };
    if !guard
        .published_identity
        .as_mut()
        .is_some_and(|id| matches_published_identity(&entry.final_path, id))
    {
        // Either `tmp_path` changed (or was renamed aside) right before `exchange` or
        // `final_path` was replaced immediately after. Re-inspect `tmp_path` before reporting
        // its state and fail closed.
        let note = guard.describe_backup_state(
            tmp_path,
            &backup_identity,
            Some("staging file changed concurrently"),
        );
        let err = anyhow::anyhow!(
            "{} staging file {} changed concurrently during publication",
            entry.label,
            tmp_path.display()
        );
        return Err(attach_recovery_notes(err, &[note]));
    }
    let Some(f) = guard
        .published_identity
        .as_ref()
        .map(PublishedIdentity::file_ref)
    else {
        let notes: Vec<String> = guard.rollback(forbidden, ops).into_iter().collect();
        return Err(attach_recovery_notes(
            anyhow::anyhow!("internal error: missing published file handle"),
            &notes,
        ));
    };
    if let Err(err) = sync_staged_permissions(
        post_meta.permissions(),
        f,
        entry.label,
        entry.raw_path,
        ops.apply_permissions,
    ) {
        let notes: Vec<String> = guard.rollback(forbidden, ops).into_iter().collect();
        return Err(attach_recovery_notes(err, &notes));
    }
    Ok(guard)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn restore_quarantined_backup(
    bak: &Path,
    bak_identity: &BackupIdentity,
    final_path: &Path,
    label: &str,
    desc: &str,
    ops: &mut PublishOps<'_>,
) -> Vec<String> {
    if !backup_matches(bak, bak_identity) {
        return vec![match std::fs::symlink_metadata(bak) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
                "cannot restore {desc} {label} because backup at {} disappeared concurrently",
                bak.display()
            ),
            Err(err) => format!(
                "cannot restore {desc} {label} because backup at {} could not be inspected ({err})",
                bak.display()
            ),
            Ok(_) if is_unverified_backup(bak_identity) => format!(
                "unverified file at {} was preserved rather than restored over {} \
                 (backup could not be verified)",
                bak.display(),
                final_path.display()
            ),
            Ok(_) => format!(
                "unverified file at {} was preserved rather than restored over {} \
                 (backup changed concurrently)",
                bak.display(),
                final_path.display()
            ),
        }];
    }
    match (ops.noreplace)(bak, final_path) {
        Ok(()) => {
            if backup_matches(final_path, bak_identity) {
                Vec::new()
            } else {
                vec![format!(
                    "rollback destination {} did not match expected {desc} identity after restore",
                    final_path.display()
                )]
            }
        }
        Err(restore_err) => vec![match std::fs::symlink_metadata(bak) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
                "cannot restore {desc} {label} because backup at {} disappeared concurrently \
                 (restore failed: {restore_err})",
                bak.display()
            ),
            Err(err) => format!(
                "cannot restore {desc} {label} because backup at {} could not be inspected \
                 ({err}; restore failed: {restore_err})",
                bak.display()
            ),
            Ok(_) if backup_matches(bak, bak_identity) => format!(
                "{desc} {label} preserved at {} (restore failed: {restore_err})",
                bak.display()
            ),
            Ok(_) => format!(
                "cannot restore {desc} {label} because backup at {} was replaced concurrently \
                 (restore failed: {restore_err})",
                bak.display()
            ),
        }],
    }
}

#[cfg(unix)]
fn take_published_identity(
    staged_file: &mut Option<std::fs::File>,
    staged_identity: (u64, u64),
    contents: &str,
) -> Result<PublishedIdentity> {
    let Some(owned_file) = staged_file.take() else {
        bail!("internal error: missing staged temp file handle after publish");
    };
    Ok(PublishedIdentity::Unix {
        file: owned_file,
        dev: staged_identity.0,
        ino: staged_identity.1,
        bytes: contents.as_bytes().to_vec(),
    })
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn handle_invalid_quarantined_backup(
    bak: &Path,
    final_path: &Path,
    label: &str,
    expected_identity: &BackupIdentity,
    ops: &mut PublishOps<'_>,
) -> Vec<String> {
    if backup_matches(bak, expected_identity) {
        return restore_quarantined_backup(
            bak,
            expected_identity,
            final_path,
            label,
            "original",
            ops,
        );
    }
    match std::fs::symlink_metadata(bak) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => vec![format!(
            "cannot restore original {label} because backup at {} disappeared concurrently",
            bak.display()
        )],
        Err(err) => vec![format!(
            "cannot restore original {label} because backup at {} could not be inspected ({err})",
            bak.display()
        )],
        Ok(_) if is_unverified_backup(expected_identity) => vec![format!(
            "unverified file at {} was preserved rather than restored over {} \
             (original destination could not be verified)",
            bak.display(),
            final_path.display()
        )],
        Ok(_) => vec![format!(
            "unverified file at {} was preserved rather than restored over {} \
             (destination or backup changed concurrently)",
            bak.display(),
            final_path.display()
        )],
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn quarantine_and_validate_existing(
    entry: &StagedReport<'_>,
    expected_identity: &BackupIdentity,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Result<(PathBuf, std::fs::Metadata, BackupIdentity)> {
    let Some(bak) = move_to_private_slot(&entry.final_path, entry.label, forbidden, ops.noreplace)?
    else {
        bail!(
            "{} target {} changed before publication",
            entry.label,
            entry.raw_path.display()
        );
    };
    let post_meta =
        match validate_existing_file(&bak, entry.raw_path, entry.label, expected_identity) {
            Ok(meta) => meta,
            Err(err) => {
                let notes = handle_invalid_quarantined_backup(
                    &bak,
                    &entry.final_path,
                    entry.label,
                    expected_identity,
                    ops,
                );
                return Err(attach_recovery_notes(err, &notes));
            }
        };
    Ok((bak, post_meta, clone_backup_identity(expected_identity)))
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn finalize_non_exchange_publish(
    label: &str,
    tmp_path: &Path,
    final_path: PathBuf,
    bak: PathBuf,
    backup_identity: BackupIdentity,
    published_identity: PublishedIdentity,
) -> Result<PublishedBackup> {
    let mut guard = PublishedBackup {
        label: label.to_string(),
        backup_description: "original",
        final_path,
        backup: Some(ParkedBackup {
            path: bak,
            identity: backup_identity,
        }),
        published_identity: Some(published_identity),
    };
    if !guard
        .published_identity
        .as_mut()
        .is_some_and(|id| matches_published_identity(&guard.final_path, id))
    {
        let notes: Vec<String> = guard
            .backup
            .as_ref()
            .map(|parked| {
                guard.describe_backup_state(
                    &parked.path,
                    &parked.identity,
                    Some("staging file changed concurrently"),
                )
            })
            .into_iter()
            .collect();
        let err = anyhow::anyhow!(
            "{label} staging file {} changed concurrently during publication",
            tmp_path.display()
        );
        return Err(attach_recovery_notes(err, &notes));
    }
    Ok(guard)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn publish_existing_entry(
    entry: &mut StagedReport<'_>,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Result<PublishedBackup> {
    prepare_existing_publish(entry, ops.apply_permissions)?;
    let expected_identity = match &entry.target {
        StagedTarget::Temp {
            expected_identity: Some(id),
            ..
        } => clone_backup_identity(id),
        StagedTarget::Temp {
            expected_identity: None,
            ..
        } => bail!("internal error: existing report missing original identity"),
        StagedTarget::Direct(_) => bail!("internal error: expected staged temp target"),
    };
    let (bak, post_meta, backup_identity) =
        quarantine_and_validate_existing(entry, &expected_identity, forbidden, ops)?;
    let StagedTarget::Temp {
        tmp_path,
        #[cfg(unix)]
        staged_file,
        staged_identity,
        committed,
        ..
    } = &mut entry.target
    else {
        bail!("internal error: expected staged temp target");
    };
    #[cfg(unix)]
    let sync_res = match staged_file.as_ref() {
        Some(f) => sync_staged_permissions(
            post_meta.permissions(),
            f,
            entry.label,
            entry.raw_path,
            ops.apply_permissions,
        ),
        None => Err(anyhow::anyhow!(
            "internal error: missing staged temp file handle"
        )),
    };
    #[cfg(not(unix))]
    let sync_res = sync_verified_staged_permissions_non_unix(
        post_meta.permissions(),
        tmp_path.as_path(),
        staged_identity,
        entry.contents,
        entry.label,
        entry.raw_path,
        "staging file",
        "before publication",
        ops.apply_permissions,
    );
    if let Err(err) = sync_res {
        let notes = restore_quarantined_backup(
            &bak,
            &backup_identity,
            &entry.final_path,
            entry.label,
            "original",
            ops,
        );
        return Err(attach_recovery_notes(err, &notes));
    }
    if let Err(err) = (ops.noreplace)(tmp_path, &entry.final_path) {
        let detail = format_publish_error_detail(&err, true);
        let notes = restore_quarantined_backup(
            &bak,
            &backup_identity,
            &entry.final_path,
            entry.label,
            "original",
            ops,
        );
        let wrapped = anyhow::Error::new(err).context(format!(
            "failed to publish {} to {}{detail}",
            entry.label,
            entry.raw_path.display()
        ));
        return Err(attach_recovery_notes(wrapped, &notes));
    }
    *committed = true;
    #[cfg(unix)]
    let published_identity =
        take_published_identity(staged_file, *staged_identity, entry.contents)?;
    #[cfg(not(unix))]
    let published_identity = PublishedIdentity::Snapshot(staged_identity.clone());
    finalize_non_exchange_publish(
        entry.label,
        tmp_path,
        entry.final_path.clone(),
        bak,
        backup_identity,
        published_identity,
    )
}

fn prepare_new_publish(
    entry: &mut StagedReport<'_>,
    apply_permissions: ApplyPermissionsFn<'_>,
) -> Result<()> {
    let StagedTarget::Temp {
        tmp_path,
        #[cfg(unix)]
        staged_file,
        staged_identity,
        initial_perms,
        ..
    } = &mut entry.target
    else {
        bail!("internal error: expected staged temp target");
    };
    #[cfg(unix)]
    {
        let Some(file_ref) = staged_file.as_mut() else {
            bail!("internal error: missing staged temp file handle");
        };
        sync_staged_permissions(
            initial_perms.clone(),
            file_ref,
            entry.label,
            entry.raw_path,
            apply_permissions,
        )?;
        verify_staged_temp_intact(
            tmp_path,
            file_ref,
            *staged_identity,
            entry.contents,
            entry.label,
        )
    }
    #[cfg(not(unix))]
    sync_verified_staged_permissions_non_unix(
        initial_perms.clone(),
        tmp_path.as_path(),
        staged_identity,
        entry.contents,
        entry.label,
        entry.raw_path,
        "staging file",
        "before publication",
        apply_permissions,
    )
}

fn publish_new_entry(
    entry: &mut StagedReport<'_>,
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Result<PublishedBackup> {
    prepare_new_publish(entry, ops.apply_permissions)?;
    let StagedTarget::Temp {
        tmp_path,
        #[cfg(unix)]
        staged_file,
        staged_identity,
        initial_perms,
        committed,
        ..
    } = &mut entry.target
    else {
        bail!("internal error: expected staged temp target");
    };

    if let Err(err) = (ops.noreplace)(tmp_path, &entry.final_path) {
        let detail = format_publish_error_detail(&err, true);
        return Err(err).with_context(|| {
            format!(
                "failed to publish {} to {}{detail}",
                entry.label,
                entry.raw_path.display()
            )
        });
    }
    *committed = true;
    #[cfg(unix)]
    let mut published_identity =
        take_published_identity(staged_file, *staged_identity, entry.contents)?;
    #[cfg(not(unix))]
    let mut published_identity = PublishedIdentity::Snapshot(staged_identity.clone());
    if !matches_published_identity(&entry.final_path, &mut published_identity) {
        bail!(
            "{} staging file {} changed concurrently during publication",
            entry.label,
            tmp_path.display()
        );
    }
    let guard = PublishedBackup {
        label: entry.label.to_string(),
        backup_description: "original",
        final_path: entry.final_path.clone(),
        backup: None,
        published_identity: Some(published_identity),
    };
    #[cfg(unix)]
    let post_sync = match guard
        .published_identity
        .as_ref()
        .map(PublishedIdentity::file_ref)
    {
        Some(f) => sync_staged_permissions(
            initial_perms.clone(),
            f,
            entry.label,
            entry.raw_path,
            ops.apply_permissions,
        ),
        None => Err(anyhow::anyhow!(
            "internal error: missing published file handle"
        )),
    };
    #[cfg(not(unix))]
    let post_sync = sync_verified_staged_permissions_non_unix(
        initial_perms.clone(),
        &entry.final_path,
        staged_identity,
        entry.contents,
        entry.label,
        entry.raw_path,
        "published file",
        "after publication",
        ops.apply_permissions,
    );
    if let Err(err) = post_sync {
        let notes: Vec<String> = guard.rollback(forbidden, ops).into_iter().collect();
        return Err(attach_recovery_notes(err, &notes));
    }
    Ok(guard)
}

fn publish_staged_reports_with(
    staged: &mut [StagedReport<'_>],
    forbidden: &[PathBuf],
    ops: &mut PublishOps<'_>,
) -> Result<()> {
    let regular_indices: Vec<usize> = staged
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| matches!(entry.target, StagedTarget::Temp { .. }).then_some(idx))
        .collect();
    let mut published: Vec<PublishedBackup> = Vec::with_capacity(regular_indices.len());
    for &idx in &regular_indices {
        let entry = &mut staged[idx];
        let existed = matches!(entry.target, StagedTarget::Temp { existed: true, .. });
        let step_result = if existed {
            publish_existing_entry(entry, forbidden, ops)
        } else {
            publish_new_entry(entry, forbidden, ops)
        };
        match step_result {
            Ok(guard) => published.push(guard),
            Err(err) => {
                let notes = rollback_published_with_notes(&mut published, forbidden, ops);
                return Err(attach_recovery_notes(err, &notes));
            }
        }
    }
    for guard in published {
        guard.commit(forbidden, ops);
    }
    Ok(())
}

fn write_stdout_report(text: &str, label: &str) -> Result<()> {
    let _ = std::io::stdout().flush();
    let report_label = format!("{label} report");
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        write_duplicated_stdio(
            std::io::stdout().as_fd(),
            Path::new("stdout"),
            &report_label,
            text,
        )
    }
    #[cfg(not(unix))]
    {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
            .with_context(|| format!("failed to write {report_label} to stdout"))
    }
}

/// Run the current pipeline without writing, then compare its canonical projected graph with the
/// sole historical source: the base revision's committed graph artifact.
fn run_changes(request: &ChangesRequest<'_>, policy: WorkerPolicy, output: Output) -> Result<()> {
    // Markdown is a report a machine publishes, exactly like JSON: stdout carries the document and
    // nothing else, so progress, verbose prose and the diagnostic summary are suppressed for both.
    let format = changes::ReportFormat::select(output.json, request.markdown)?;
    let output = if format.suppresses_prose() {
        output.machine()
    } else {
        output
    };
    let cwd = std::env::current_dir()?;
    check_distinct_report_outputs(request.markdown_output, request.json_output, &cwd)?;
    let root = project_root()?;
    let total_start = Instant::now();
    output.verbose(format!("changes: loading base {}", request.base_reference));
    let base = gnr8_engine::changes::load_base_graph(&root, request.base_reference)?;

    output.verbose(if request.graph_only {
        "changes: running current pipeline (graph-only)"
    } else {
        "changes: running current pipeline"
    });
    let (graph, diagnostics, worker_origin, timings) = if request.graph_only {
        let run = gnr8_engine::worker::run_graph_pipeline(&root, policy, cache_store().as_ref())?;
        (
            run.outcome.graph,
            run.outcome.diagnostics,
            run.worker_origin,
            run.outcome.timings,
        )
    } else {
        let run = gnr8_engine::worker::run_pipeline_with_options(
            &root,
            policy,
            cache_store().as_ref(),
            gnr8_engine::pipeline::RunOptions::none(),
        )?;
        (
            run.outcome.graph,
            run.outcome.diagnostics,
            run.worker_origin,
            run.outcome.timings,
        )
    };
    let exempt_tags: std::collections::BTreeSet<String> =
        request.exempt_tags.iter().cloned().collect();
    let report = gnr8_engine::changes::diff_base_graph(
        &base,
        &graph,
        &exempt_tags,
        request.gate_operations,
    )?;

    let markdown_text = (format == changes::ReportFormat::Markdown
        || request.markdown_output.is_some())
    .then(|| changes::render_markdown(&base, &report));
    let json_text = if format == changes::ReportFormat::Json || request.json_output.is_some() {
        Some(changes::render_json(&base, &report)?)
    } else {
        None
    };
    let mut report_files: Vec<(&Path, &str, &str)> = Vec::new();
    if let (Some(path), Some(text)) = (request.markdown_output, markdown_text.as_deref()) {
        report_files.push((path, "--markdown-output", text));
    }
    if let (Some(path), Some(text)) = (request.json_output, json_text.as_deref()) {
        report_files.push((path, "--json-output", text));
    }
    write_report_files(&report_files, &cwd)?;

    print_diagnostics(output, &diagnostics);
    match format {
        changes::ReportFormat::Markdown => {
            if let Some(text) = markdown_text {
                write_stdout_report(&text, "Markdown")?;
            }
        }
        changes::ReportFormat::Json => {
            if let Some(text) = json_text {
                write_stdout_report(&text, "JSON")?;
            }
        }
        changes::ReportFormat::Human => {
            write_stdout_report(&changes::render_human(&report), "human")?;
            output.verbose(format!("base resolved: {}", base.commit));
            output.verbose(format!("worker: {}", worker_origin.label()));
            print_phase_timings(output, &timings, None);
            output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
        }
    }
    if report.is_gating() {
        std::io::stdout().flush()?;
        std::process::exit(1);
    }
    Ok(())
}

fn print_phase_timings(
    output: Output,
    timings: &gnr8_engine::pipeline::PipelineTimings,
    write_plan: Option<Duration>,
) {
    if output.json || output.verbose < 2 {
        return;
    }
    let memo = match timings.emission_memo_hit {
        Some(true) => "hit",
        Some(false) => "miss",
        None => "off",
    };
    let mut line = format!(
        "phases: worker={}ms extract={}ms transforms={}ms projection={}ms emit={}ms (memo={memo}, gofmt={}ms) posts={}ms verify_plan={}ms shutdown={}ms",
        duration_ms(timings.worker),
        duration_ms(timings.extract),
        duration_ms(timings.transforms),
        duration_ms(timings.projection),
        duration_ms(timings.emit),
        duration_ms(timings.gofmt),
        duration_ms(timings.posts),
        duration_ms(timings.verify_plan),
        duration_ms(timings.worker_shutdown),
    );
    if let Some(write_plan) = write_plan {
        let _ = std::fmt::Write::write_fmt(
            &mut line,
            format_args!(" write_plan={}ms", duration_ms(write_plan)),
        );
    }
    output.verbose(line);
}

/// The machine's shared cache for this invocation, or `None` when sharing is off.
///
/// This is the process's ONE reading of the environment for it: the engine takes the resolved store
/// as an argument everywhere below, so no library call can pick up an ambient one and no test can
/// reach the developer's own store by accident.
pub(crate) fn cache_store() -> Option<Store> {
    Store::from_env()
}

/// Resolve what this invocation may do with the project's `.gnr8/` crate.
///
/// `--no-execute` implies `--no-build`: refusing to run the worker while still compiling it would
/// execute `build.rs` and every proc macro in its dependency tree, which is the same trust decision.
fn worker_policy(cli: &Cli) -> WorkerPolicy {
    if cli.no_execute {
        WorkerPolicy::no_execute()
    } else if cli.no_build {
        WorkerPolicy::no_build()
    } else {
        WorkerPolicy::default()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Output {
    pub(crate) json: bool,
    verbose: u8,
}

impl Output {
    pub(crate) fn new(json: bool, verbose: u8) -> Self {
        Self { json, verbose }
    }

    /// Suppress human prose because stdout carries one machine-readable document.
    fn machine(self) -> Self {
        Self { json: true, ..self }
    }

    pub(crate) fn progress(self, message: impl AsRef<str>) {
        if !self.json {
            let _ = writeln!(std::io::stdout(), "{}", message.as_ref());
        }
    }

    pub(crate) fn verbose(self, message: impl AsRef<str>) {
        if !self.json && self.verbose > 0 {
            let _ = writeln!(std::io::stdout(), "  {}", message.as_ref());
        }
    }

    fn verbose_paths(self, label: &str, paths: &[String]) {
        self.verbose_paths_at(2, label, paths);
    }

    /// Print a path list once verbosity reaches `level`.
    ///
    /// Actionable lists (the outputs that made `check` fail) are printed at `-v`, because the
    /// failure message tells the user that is where the paths are. Bulk lists stay at `-vv`.
    fn verbose_paths_at(self, level: u8, label: &str, paths: &[String]) {
        if self.json || self.verbose < level || paths.is_empty() {
            return;
        }
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "  {label}:");
        for path in paths {
            let _ = writeln!(stdout, "    {path}");
        }
    }
}

/// The current project root, resolved against the working directory. The child runs with this as its
/// `current_dir`, and `regenerate`/`plan_only` resolve output paths against it. A `current_dir` failure
/// surfaces as `CoreError::Workspace` (clean message, never a panic).
pub(crate) fn project_root() -> Result<std::path::PathBuf, gnr8_engine::CoreError> {
    std::env::current_dir().map_err(|e| gnr8_engine::CoreError::Workspace {
        message: format!("failed to resolve the current directory: {e}"),
    })
}

/// Scaffold the mandatory `.gnr8/` generation crate in the working directory (idempotent) and
/// summarize the outcome. Re-running over an existing crate preserves the user's `src/main.rs` and
/// reports "nothing to do" (D-01). `--json` emits the created/skipped lists.
///
/// With `--upgrade` it instead repoints an existing manifest at this gnr8's SDK and prints the
/// `src/main.rs` edits it deliberately does not make for you.
fn run_init(
    source: Option<SourcePreset>,
    sdk: Option<SdkPreset>,
    upgrade: bool,
    output: Output,
) -> Result<()> {
    let root = project_root()?;
    if upgrade {
        return run_init_upgrade(&root, output);
    }
    let source = source.unwrap_or(SourcePreset::GoGin);
    let sdk = sdk.unwrap_or_else(|| default_sdk_for_source(source));
    let outcome =
        gnr8_engine::workspace::init_with_presets(&root, map_source(source), map_sdk(sdk))?;

    if output.json {
        #[derive(serde::Serialize)]
        struct InitReport {
            created: Vec<String>,
            skipped: Vec<String>,
            source: &'static str,
            sdk: &'static str,
        }
        let report = InitReport {
            created: outcome.created.clone(),
            skipped: outcome.skipped.clone(),
            source: source_name(source),
            sdk: sdk_name(sdk),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if outcome.created.is_empty() {
        output.progress("init: nothing to do (.gnr8 already initialized)");
    } else {
        output.progress(format!(
            "init: created {} file(s) in .gnr8/",
            outcome.created.len()
        ));
    }
    output.verbose(format!("source: {}", source_name(source)));
    output.verbose(format!("sdk: {}", sdk_name(sdk)));
    output.verbose_paths_at(1, "created", &outcome.created);
    output.verbose_paths_at(1, "skipped", &outcome.skipped);
    Ok(())
}

/// The `src/main.rs` edits `--upgrade` deliberately leaves to the user.
const UPGRADE_SOURCE_STEPS: [&str; 3] = [
    "replace `gnr8::runner::run(` with `gnr8::worker::run(`",
    "wrap each of your own stages in `Custom(...)`, e.g. `.transform(Custom(MyTransform))`",
    "replace `gnr8::CoreError` with `gnr8::Error` in your stage signatures",
];

/// Repoint an existing `.gnr8/Cargo.toml` and report what is left to do by hand.
fn run_init_upgrade(root: &Path, output: Output) -> Result<()> {
    let outcome = gnr8_engine::workspace::upgrade(root)?;

    if output.json {
        #[derive(serde::Serialize)]
        struct UpgradeReport {
            changed: Vec<String>,
            already_current: bool,
            source_steps: Vec<&'static str>,
        }
        let report = UpgradeReport {
            changed: outcome.changed.clone(),
            already_current: outcome.already_current,
            source_steps: UPGRADE_SOURCE_STEPS.to_vec(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if outcome.changed.is_empty() {
        output.progress("init --upgrade: .gnr8/Cargo.toml already names this gnr8's SDK");
    } else {
        output.progress(format!(
            "init --upgrade: updated {} file(s)",
            outcome.changed.len()
        ));
        output.verbose_paths_at(1, "changed", &outcome.changed);
    }
    println!("Finish in .gnr8/src/main.rs (gnr8 does not edit your Rust):");
    for step in UPGRADE_SOURCE_STEPS {
        println!("  - {step}");
    }
    Ok(())
}

fn default_sdk_for_source(source: SourcePreset) -> SdkPreset {
    match source {
        SourcePreset::GoGin => SdkPreset::Go,
        SourcePreset::Fastapi | SourcePreset::Flask => SdkPreset::Python,
        SourcePreset::Nestjs => SdkPreset::Typescript,
    }
}

fn map_source(source: SourcePreset) -> gnr8_engine::workspace::SourcePreset {
    match source {
        SourcePreset::GoGin => gnr8_engine::workspace::SourcePreset::GoGin,
        SourcePreset::Fastapi => gnr8_engine::workspace::SourcePreset::FastApi,
        SourcePreset::Flask => gnr8_engine::workspace::SourcePreset::Flask,
        SourcePreset::Nestjs => gnr8_engine::workspace::SourcePreset::NestJs,
    }
}

fn map_sdk(sdk: SdkPreset) -> gnr8_engine::workspace::SdkPreset {
    match sdk {
        SdkPreset::Go => gnr8_engine::workspace::SdkPreset::Go,
        SdkPreset::Python => gnr8_engine::workspace::SdkPreset::Python,
        SdkPreset::Typescript => gnr8_engine::workspace::SdkPreset::TypeScript,
    }
}

fn source_name(source: SourcePreset) -> &'static str {
    match source {
        SourcePreset::GoGin => "go-gin",
        SourcePreset::Fastapi => "fastapi",
        SourcePreset::Flask => "flask",
        SourcePreset::Nestjs => "nestjs",
    }
}

fn sdk_name(sdk: SdkPreset) -> &'static str {
    match sdk {
        SdkPreset::Go => "go",
        SdkPreset::Python => "python",
        SdkPreset::Typescript => "typescript",
    }
}

const BASIC_GUIDE: &str = include_str!("../../../docs/AGENT-USAGE.md");
const GO_GIN_PY_TS_GUIDE: &str =
    include_str!("../../../docs/guides/go-gin-to-python-typescript.md");
const PYTHON_API_PY_SDK_GUIDE: &str =
    include_str!("../../../docs/guides/python-apis-to-python-sdk.md");
const NESTJS_TS_GUIDE: &str = include_str!("../../../docs/guides/nestjs-to-typescript-sdk.md");

#[derive(Clone, Copy, Debug, serde::Serialize)]
struct GuideSummary {
    id: &'static str,
    title: &'static str,
    summary: &'static str,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
struct Guide {
    id: &'static str,
    title: &'static str,
    summary: &'static str,
    markdown: &'static str,
}

fn run_guide(topic: Option<GuideTopic>, output: Output) -> Result<()> {
    let guide = guide_for(topic);
    if output.json {
        #[derive(serde::Serialize)]
        struct GuideReport {
            id: &'static str,
            title: &'static str,
            summary: &'static str,
            markdown: &'static str,
            available: Vec<GuideSummary>,
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&GuideReport {
                id: guide.id,
                title: guide.title,
                summary: guide.summary,
                markdown: guide.markdown,
                available: guide_summaries(),
            })?
        );
    } else {
        print!("{}", guide.markdown);
    }
    Ok(())
}

fn guide_for(topic: Option<GuideTopic>) -> Guide {
    match topic {
        None => Guide {
            id: "basic",
            title: "Basic gnr8 Agent Guide",
            summary: "Default workflow, supported source/SDK presets, common edits, recovery, and CI.",
            markdown: BASIC_GUIDE,
        },
        Some(GuideTopic::GoGinToPythonTypescript) => Guide {
            id: "go-gin-to-python-typescript",
            title: "Go/Gin Backend to Python and TypeScript SDKs",
            summary: "Complex Go/Gin setup with OpenAPI plus Python and TypeScript SDK targets.",
            markdown: GO_GIN_PY_TS_GUIDE,
        },
        Some(GuideTopic::PythonApisToPythonSdk) => Guide {
            id: "python-apis-to-python-sdk",
            title: "FastAPI or Flask Backend to Python SDK",
            summary: "Python API source extraction with typed models, diagnostics, and Python SDK output.",
            markdown: PYTHON_API_PY_SDK_GUIDE,
        },
        Some(GuideTopic::NestjsToTypescriptSdk) => Guide {
            id: "nestjs-to-typescript-sdk",
            title: "NestJS Backend to TypeScript SDK",
            summary: "NestJS controller and DTO extraction using the project TypeScript toolchain.",
            markdown: NESTJS_TS_GUIDE,
        },
    }
}

fn guide_summaries() -> Vec<GuideSummary> {
    vec![
        guide_for(Some(GuideTopic::GoGinToPythonTypescript)),
        guide_for(Some(GuideTopic::PythonApisToPythonSdk)),
        guide_for(Some(GuideTopic::NestjsToTypescriptSdk)),
    ]
    .into_iter()
    .map(|guide| GuideSummary {
        id: guide.id,
        title: guide.title,
        summary: guide.summary,
    })
    .collect()
}

/// A serializable generate/check report: the per-bucket counts + paths. The human render summarizes the
/// counts; `--json` serializes this struct.
#[derive(Debug, serde::Serialize)]
struct LifecycleReport {
    /// Paths written (new or changed; under `--force`, overwritten user edits).
    written: Vec<String>,
    /// Paths byte-identical and therefore not rewritten (no-op).
    unchanged: Vec<String>,
    /// Paths protected (user-edited / pre-existing) and skipped — overwrite with `--force`.
    skipped: Vec<String>,
    /// Stale generated-output files deleted during this generation.
    deleted: Vec<String>,
    /// Per-bucket path counts.
    counts: LifecycleCounts,
    /// Timing buckets in milliseconds.
    timings_ms: LifecycleTimings,
    /// Diagnostic counts from the pipeline.
    diagnostics: DiagnosticCounts,
    /// How this run obtained the project's worker: `built`, `reused`, or `restored`.
    worker: String,
    /// Number of source/input files considered.
    source_files: usize,
    /// Number of generated artifact files considered.
    artifact_files: usize,
}

#[derive(Debug, serde::Serialize)]
struct LifecycleCounts {
    written: usize,
    unchanged: usize,
    skipped: usize,
    deleted: usize,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct LifecycleTimings {
    pub(crate) pipeline: u128,
    pub(crate) write: u128,
    pub(crate) total: u128,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct DiagnosticCounts {
    pub(crate) total: usize,
    pub(crate) info: usize,
    pub(crate) warn: usize,
    pub(crate) error: usize,
}

/// Run `gnr8 generate` (+ `--force`): run the project's pipeline, then write only changed files and
/// report counts. Every protected (user-edited) file is named in a stderr warning so the "no silent
/// clobbering" protection is VISIBLE (T-04-02-04). Pipeline diagnostics are surfaced too. `--json`
/// serializes the counts. A missing `.gnr8/` (run `gnr8 init`), a compile error in the user's
/// pipeline, or a missing Go toolchain surface via the anyhow boundary, never a panic.
fn run_generate(force: bool, policy: WorkerPolicy, output: Output) -> Result<()> {
    let root = project_root()?;
    let total_start = Instant::now();

    output.progress("generate: running pipeline");
    let pipeline_start = Instant::now();
    let run = gnr8_engine::worker::run_pipeline_with_options(
        &root,
        policy,
        cache_store().as_ref(),
        gnr8_engine::pipeline::RunOptions::none(),
    )?;
    let pipeline_elapsed = pipeline_start.elapsed();

    output.progress("generate: writing outputs");
    let write_start = Instant::now();
    let outcome = gnr8_engine::lifecycle::regenerate_with_anchors(
        &root,
        &run.outcome.artifacts,
        &run.outcome.output_anchors,
        force,
    )?;
    let write_elapsed = write_start.elapsed();

    let unreached_models = if !outcome.written.is_empty() || !outcome.deleted.is_empty() {
        gnr8_engine::pipeline::unreached_models(&run.plan, &run.outcome.graph)?
    } else {
        Vec::new()
    };

    let diagnostics = run.outcome.diagnostics;
    print_diagnostics(output, &diagnostics);
    for note in unreached_model_notes(
        &unreached_models,
        &outcome.written,
        &outcome.deleted,
        output.verbose > 0,
    ) {
        eprintln!("{note}");
    }
    // Warn (stderr) for every protected file so the user SEES which outputs were not clobbered.
    for path in &outcome.skipped {
        eprintln!(
            "warning: {path} was hand-edited since gnr8 last wrote it — skipped (use --force to overwrite)"
        );
    }

    let skipped_count = outcome.skipped.len();
    if output.json {
        let counts = LifecycleCounts {
            written: outcome.written.len(),
            unchanged: outcome.unchanged.len(),
            skipped: outcome.skipped.len(),
            deleted: outcome.deleted.len(),
        };
        let report = LifecycleReport {
            written: outcome.written,
            unchanged: outcome.unchanged,
            skipped: outcome.skipped,
            deleted: outcome.deleted,
            counts,
            timings_ms: LifecycleTimings {
                pipeline: duration_ms(pipeline_elapsed),
                write: duration_ms(write_elapsed),
                total: duration_ms(total_start.elapsed()),
            },
            diagnostics: diagnostic_counts(&diagnostics),
            worker: run.worker_origin.label().to_string(),
            source_files: run.outcome.source_files,
            artifact_files: run.outcome.artifacts.len(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let summary = lifecycle_summary(&outcome);
        output.progress(format!("generate: done ({summary})"));
        output.verbose(format!("worker: {}", run.worker_origin.label()));
        output.verbose(format!("parsed/input files: {}", run.outcome.source_files));
        output.verbose(format!("artifacts: {}", run.outcome.artifacts.len()));
        output.verbose(format!("pipeline: {}", fmt_duration(pipeline_elapsed)));
        print_phase_timings(output, &run.outcome.timings, Some(write_elapsed));
        output.verbose(format!("write plan: {}", fmt_duration(write_elapsed)));
        output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
        output.verbose_paths("written", &outcome.written);
        output.verbose_paths("deleted", &outcome.deleted);
        output.verbose_paths("skipped", &outcome.skipped);
    }
    if skipped_count > 0 {
        eprintln!("error: generation incomplete: {skipped_count} protected output(s) were skipped");
        std::io::stdout().flush()?;
        std::io::stderr().flush()?;
        std::process::exit(1);
    }
    Ok(())
}

/// Run `gnr8 check`: run the project's pipeline, then DRY-RUN the same `plan_writes` decision (no
/// writes, no manifest save). Exits NON-ZERO (code 1) if any output is stale (`Write`) or drifted
/// (`UserEdited`); exits 0 when every output is `Unchanged`. Reuses the exact pure decision function —
/// zero new policy. `--json` emits the stale/drifted path lists. Pipeline errors flow through the anyhow
/// boundary, never a panic.
#[allow(clippy::too_many_lines)]
fn run_check(policy: WorkerPolicy, output: Output) -> Result<()> {
    let root = project_root()?;
    let total_start = Instant::now();

    output.progress("check: running pipeline");
    let pipeline_start = Instant::now();
    let run = gnr8_engine::worker::run_pipeline_with_options(
        &root,
        policy,
        cache_store().as_ref(),
        gnr8_engine::pipeline::RunOptions::none(),
    )?;
    let pipeline_elapsed = pipeline_start.elapsed();

    output.progress("check: planning writes");
    let plan_start = Instant::now();
    let plan = gnr8_engine::lifecycle::plan_only(&root, &run.outcome.artifacts)?;
    let plan_elapsed = plan_start.elapsed();
    let diagnostics = run.outcome.diagnostics;

    // `check` is the CI gate, so it is the run whose diagnostics a reader most needs. It printed
    // none: a gate that failed on drift reported a count of stale paths and nothing about WHY the
    // outputs changed, which is what made the toolchain failure in issue #67 take a manual diff to
    // find. `generate` has always printed these; `check` now says the same thing.
    print_diagnostics(output, &diagnostics);

    // Partition the plan into stale (would be written) vs drifted (user-edited) vs clean (unchanged).
    let mut stale: Vec<String> = Vec::new();
    let mut drifted: Vec<String> = Vec::new();
    let mut clean: Vec<String> = Vec::new();
    for file in &plan.files {
        match file.action {
            gnr8_engine::lifecycle::WriteAction::Write => stale.push(file.path.clone()),
            gnr8_engine::lifecycle::WriteAction::UserEdited => drifted.push(file.path.clone()),
            gnr8_engine::lifecycle::WriteAction::Unchanged => clean.push(file.path.clone()),
        }
    }
    let has_drift = plan.has_drift();

    if output.json {
        #[derive(serde::Serialize)]
        struct CheckReport {
            up_to_date: bool,
            stale: Vec<String>,
            drifted: Vec<String>,
            unchanged: Vec<String>,
            counts: CheckCounts,
            timings_ms: LifecycleTimings,
            diagnostics: DiagnosticCounts,
            worker: String,
            source_files: usize,
            artifact_files: usize,
        }
        #[derive(serde::Serialize)]
        struct CheckCounts {
            stale: usize,
            drifted: usize,
            unchanged: usize,
        }
        let report = CheckReport {
            up_to_date: !has_drift,
            stale: stale.clone(),
            drifted: drifted.clone(),
            unchanged: clean.clone(),
            counts: CheckCounts {
                stale: stale.len(),
                drifted: drifted.len(),
                unchanged: clean.len(),
            },
            timings_ms: LifecycleTimings {
                pipeline: duration_ms(pipeline_elapsed),
                write: duration_ms(plan_elapsed),
                total: duration_ms(total_start.elapsed()),
            },
            diagnostics: diagnostic_counts(&diagnostics),
            worker: run.worker_origin.label().to_string(),
            source_files: run.outcome.source_files,
            artifact_files: run.outcome.artifacts.len(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if has_drift {
        output.progress(format!(
            "check: not up to date ({} stale, {} drifted; run `gnr8 generate`, or `gnr8 check -v` for paths)",
            stale.len(),
            drifted.len()
        ));
    } else {
        output.progress(format!("check: up to date ({} unchanged)", clean.len()));
    }
    output.verbose(format!("worker: {}", run.worker_origin.label()));
    output.verbose(format!("parsed/input files: {}", run.outcome.source_files));
    output.verbose(format!("outputs checked: {}", plan.files.len()));
    output.verbose(format!("pipeline: {}", fmt_duration(pipeline_elapsed)));
    print_phase_timings(output, &run.outcome.timings, Some(plan_elapsed));
    output.verbose(format!("write plan: {}", fmt_duration(plan_elapsed)));
    output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
    // The failure message promises these paths at `-v`, so print them at `-v`.
    output.verbose_paths_at(1, "stale", &stale);
    output.verbose_paths_at(1, "drifted", &drifted);

    if has_drift {
        // Deliberate non-zero exit so `gnr8 check` is a usable CI gate (RESEARCH Open Q 3).
        std::process::exit(1);
    }
    Ok(())
}

/// Run `gnr8 verify`: generate in memory, then run every generated SDK contract test with its own
/// language's test tool.
///
/// A compiling SDK can still send the wrong request, so this is the executable half of the
/// guarantee `doctor` only checks structurally. The suites come from the pipeline's targets, the
/// artifacts are materialized into a temp tree (so a stale working tree cannot pass), and each
/// suite's runner reports what its tool actually did. Exits 1 when any suite fails — the gate,
/// matching `check` — and surfaces a run-stopping problem through the anyhow boundary.
fn run_verify(policy: WorkerPolicy, output: Output) -> Result<()> {
    let root = project_root()?;
    let total_start = Instant::now();

    // `verify`'s output IS the report, like `changes`: progress lines would bury the verdict.
    output.verbose("verify: running pipeline");
    let pipeline_start = Instant::now();
    let run = gnr8_engine::worker::run_pipeline_with_options(
        &root,
        policy,
        cache_store().as_ref(),
        gnr8_engine::pipeline::RunOptions {
            verification_suites: true,
            unreached_models: false,
        },
    )?;
    // Docs suites are built here, their only consumer, not on every pipeline run.
    let docs = gnr8_engine::pipeline::docs_suites_of_run(&run.plan, &run.outcome.artifacts)?;
    let pipeline_elapsed = pipeline_start.elapsed();

    let diagnostics = run.outcome.diagnostics;
    print_diagnostics(output, &diagnostics);

    if run.outcome.contract_test_suites.is_empty()
        && run.outcome.cli_help_suites.is_empty()
        && docs.is_empty()
    {
        bail!(
            "no SDK contract tests or generated CLI help checks to run, and no docs samples — add an SDK, CLI or StaticDocs target to .gnr8/src/main.rs"
        );
    }

    output.verbose("verify: running SDK contract tests and CLI help checks");
    let run_start = Instant::now();
    let suites = verify::run_suites(
        &root,
        &run.outcome.contract_test_suites,
        &run.outcome.artifacts,
    );
    let cli_suites =
        verify::run_cli_help_suites(&root, &run.outcome.cli_help_suites, &run.outcome.artifacts);
    let docs_suites = verify::run_docs_suites(&root, &docs, &run.outcome.artifacts);
    let run_elapsed = run_start.elapsed();

    let report = verify::VerifyReport::new(
        suites,
        cli_suites,
        docs_suites,
        verify::VerifyTimings {
            pipeline: duration_ms(pipeline_elapsed),
            tests: duration_ms(run_elapsed),
            total: duration_ms(total_start.elapsed()),
        },
        diagnostic_counts(&diagnostics),
        run.worker_origin.label().to_string(),
    );

    if output.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.render_human());
        output.verbose(format!("worker: {}", run.worker_origin.label()));
        output.verbose(format!("pipeline: {}", fmt_duration(pipeline_elapsed)));
        print_phase_timings(output, &run.outcome.timings, None);
        output.verbose(format!(
            "verification checks: {}",
            fmt_duration(run_elapsed)
        ));
        output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
    }

    if !report.verified {
        for suite in report.failures() {
            eprintln!(
                "error: {} contract tests failed: {}",
                suite.label,
                suite.reason()
            );
        }
        for message in report.cli_failure_messages() {
            eprintln!("error: {message}");
        }
        if report.no_checks_executed() {
            eprintln!("error: no checks executed: every generated check was skipped");
        }
        std::io::stdout().flush()?;
        std::io::stderr().flush()?;
        // Deliberate non-zero exit so `gnr8 verify` is a usable CI gate (mirrors run_check).
        std::process::exit(1);
    }
    Ok(())
}

/// Probe whether the DETECTED source language's toolchain is ACTUALLY ready, returning `(language,
/// present)`.
///
/// One `gnr8_engine::analyze::source_toolchain` decision over the project root picks the language (the
/// `.gnr8/` crate is excluded from that scan in core, so it does not spoof detection — Open Q2). That
/// SINGLE decision then routes to exactly one readiness check (no try-go-then-python fallback — AGENTS.md
/// rule 3):
/// - Go/Python: spawn the discrete probe binary (`go version` / `python3 --version`) and require it to
///   EXIT SUCCESSFULLY (WR-05). `.output().map(|o| o.status.success())` — a spawn `io::Error` (binary not
///   found) OR a non-zero exit (a broken/stub binary that cannot even run `--version`) both mean NOT
///   ready, so doctor no longer reports a non-functional shim as healthy.
/// - TypeScript: the real toolchain is `node` AND the user's `typescript`. Delegate to the core probe
///   (`tsextract/probe.js`, which runs the SAME `ts.resolveTypescript` `generate` uses) so a project
///   with `node` but no `typescript` reports UNHEALTHY up front instead of passing doctor then failing
///   at generate (WR-02). Still one source of truth — the probe reuses the extractor's resolution.
///
/// On `Err` (empty/ambiguous source) the language is `"unknown"` and the toolchain is reported absent —
/// surfaced as a doctor finding, never a panic. The binary name is one of three compile-time
/// `&'static str` arms and the args are literals, never `sh -c` (T-06-01).
fn probe_source_lang_toolchain(root: &std::path::Path) -> (String, bool) {
    let Ok(toolchain) = gnr8_engine::analyze::source_toolchain(&root.to_string_lossy()) else {
        return ("unknown".to_string(), false);
    };
    let present = if toolchain == gnr8_engine::analyze::SourceToolchain::TypeScript {
        // TypeScript's real toolchain is `node` + a resolvable `typescript`; the core probe verifies
        // BOTH via the same resolution `generate` uses (WR-02 — one source of truth, no fallback).
        gnr8_engine::analyze::typescript_toolchain_present(&root.to_string_lossy())
    } else {
        // Go/Python are wholly `go`/`python3`: spawn the discrete probe binary and require a SUCCESSFUL
        // exit (WR-05) — spawn-success alone masked a broken binary that exits non-zero. `go` uses the
        // bare `version` subcommand; `python3` uses the `--version` flag.
        let version_arg = if toolchain.probe_binary() == "go" {
            "version"
        } else {
            "--version"
        };
        std::process::Command::new(toolchain.probe_binary())
            .arg(version_arg)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    (toolchain.language().to_string(), present)
}

fn probe_source_lang_toolchain_from_roots(
    project_root: &Path,
    input_roots: &[String],
) -> Option<(String, bool)> {
    let mut resolved: Option<(String, bool)> = None;
    for input_root in input_roots {
        let (language, present) = probe_source_lang_toolchain(&project_root.join(input_root));
        if language == "unknown" {
            continue;
        }
        match &mut resolved {
            None => resolved = Some((language, present)),
            Some((existing_language, existing_present)) if existing_language == &language => {
                *existing_present = *existing_present && present;
            }
            Some(_) => return None,
        }
    }
    resolved
}

fn reconcile_doctor_source_probe(
    project_root: &Path,
    initial: (String, bool),
    pipeline_ran: bool,
    input_roots: &[String],
) -> (String, bool) {
    if !pipeline_ran {
        return initial;
    }

    if let Some((language, present)) =
        probe_source_lang_toolchain_from_roots(project_root, input_roots)
    {
        return (language, present || pipeline_ran);
    }

    if !initial.1 {
        return ("configured".to_string(), true);
    }

    initial
}

fn readiness_for_target(
    target: &gnr8_engine::sdk::ReadinessTarget,
    artifacts: &[gnr8_engine::sdk::Artifact],
) -> doctor::SdkReadiness {
    use gnr8_engine::sdk::ReadinessKind;

    let output_path = target.output_path.as_str();
    match target.kind {
        ReadinessKind::OpenApi => artifacts
            .iter()
            .find(|artifact| artifact.path == output_path)
            .map_or_else(
                || {
                    doctor::SdkReadiness::not_ready(
                        "openapi",
                        output_path,
                        "built-in OpenAPI parser",
                        "declared OpenAPI target did not emit its artifact",
                    )
                },
                |artifact| validate_openapi_target(&artifact.path, &artifact.text),
            ),
        ReadinessKind::Go => validate_go_target(output_path, artifacts),
        ReadinessKind::Python => validate_python_target(output_path, artifacts),
        ReadinessKind::TypeScript => validate_typescript_target(output_path, artifacts),
    }
}

pub(crate) fn path_extension_is(path: &str, ext: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(ext))
}

fn validate_openapi_target(path: &str, text: &str) -> doctor::SdkReadiness {
    match gnr8_engine::sdk::validate_openapi_artifact(text, Path::new(path)) {
        Ok(()) => doctor::SdkReadiness::ready("openapi", path, "built-in OpenAPI parser"),
        Err(err) => doctor::SdkReadiness::not_ready(
            "openapi",
            path,
            "built-in OpenAPI parser",
            err.to_string(),
        ),
    }
}

fn validate_go_target(
    anchor: &str,
    artifacts: &[gnr8_engine::sdk::Artifact],
) -> doctor::SdkReadiness {
    const TOOLCHAIN: &str = "go test ./...; go vet ./...";
    if let Err(reason) = command_available("go", &["version"]) {
        return doctor::SdkReadiness::not_ready("go", anchor, TOOLCHAIN, reason);
    }
    let Ok(materialized) = materialize_artifact_group(anchor, artifacts, "go", None) else {
        return doctor::SdkReadiness::not_ready(
            "go",
            anchor,
            TOOLCHAIN,
            "failed to materialize generated Go SDK for readiness",
        );
    };
    if !materialized.target_dir.join("go.mod").is_file() {
        return doctor::SdkReadiness::not_ready(
            "go",
            anchor,
            TOOLCHAIN,
            "generated Go SDK is missing go.mod package metadata",
        );
    }
    if let Err(reason) = command_success_in(
        "go",
        &["test", "./..."],
        &materialized.target_dir,
        &[("GOPROXY", "off")],
    ) {
        return doctor::SdkReadiness::not_ready("go", anchor, TOOLCHAIN, reason);
    }
    if let Err(reason) = command_success_in(
        "go",
        &["vet", "./..."],
        &materialized.target_dir,
        &[("GOPROXY", "off")],
    ) {
        return doctor::SdkReadiness::not_ready("go", anchor, TOOLCHAIN, reason);
    }
    doctor::SdkReadiness::ready("go", anchor, TOOLCHAIN)
}

fn validate_python_target(
    anchor: &str,
    artifacts: &[gnr8_engine::sdk::Artifact],
) -> doctor::SdkReadiness {
    const TOOLCHAIN: &str = "python3 -m py_compile; import package";
    if let Err(reason) = command_available("python3", &["--version"]) {
        return doctor::SdkReadiness::not_ready("python", anchor, TOOLCHAIN, reason);
    }
    let Ok(materialized) = materialize_artifact_group(anchor, artifacts, "python", None) else {
        return doctor::SdkReadiness::not_ready(
            "python",
            anchor,
            TOOLCHAIN,
            "failed to materialize generated Python SDK for readiness",
        );
    };
    let package_dir = python_package_root(&materialized.target_dir, &materialized.root);
    let py_files = artifacts
        .iter()
        .filter(|artifact| path_extension_is(&artifact.path, "py"))
        .map(|artifact| materialized.root.join(&artifact.path))
        .collect::<Vec<_>>();
    if py_files.is_empty() {
        return doctor::SdkReadiness::not_ready(
            "python",
            anchor,
            TOOLCHAIN,
            "generated Python SDK contains no .py files",
        );
    }
    if let Err(reason) = python_compile(&py_files) {
        return doctor::SdkReadiness::not_ready("python", anchor, TOOLCHAIN, reason);
    }
    match python_import_package_result(&package_dir) {
        Ok(warnings) if warnings.is_empty() => doctor::SdkReadiness::ready(
            "python",
            package_dir_display(anchor, &package_dir, &materialized),
            TOOLCHAIN,
        ),
        Ok(warnings) => doctor::SdkReadiness::ready_with_warnings(
            "python",
            package_dir_display(anchor, &package_dir, &materialized),
            TOOLCHAIN,
            warnings,
        ),
        Err(reason) => doctor::SdkReadiness::not_ready("python", anchor, TOOLCHAIN, reason),
    }
}

fn package_dir_display(
    anchor: &str,
    package_dir: &Path,
    materialized: &MaterializedTarget,
) -> String {
    package_dir.strip_prefix(&materialized.root).map_or_else(
        |_| anchor.to_string(),
        |rel| rel.to_string_lossy().replace('\\', "/"),
    )
}

/// Prefer the package root (directory with `__init__.py` or `pyproject.toml`) over a nested anchor.
///
/// The walk is bounded by `root` — the materialized tree — so it can never escape into the ambient
/// filesystem and adopt an unrelated `__init__.py` as the package root.
pub(crate) fn python_package_root(target_dir: &Path, root: &Path) -> PathBuf {
    let is_package =
        |dir: &Path| dir.join("pyproject.toml").is_file() || dir.join("__init__.py").is_file();
    if is_package(target_dir) {
        return target_dir.to_path_buf();
    }
    let mut current = target_dir;
    while let Some(parent) = current.parent() {
        if !parent.starts_with(root) {
            break;
        }
        if is_package(parent) {
            return parent.to_path_buf();
        }
        current = parent;
    }
    target_dir.to_path_buf()
}

fn validate_typescript_target(
    anchor: &str,
    artifacts: &[gnr8_engine::sdk::Artifact],
) -> doctor::SdkReadiness {
    const TOOLCHAIN: &str = "node + typescript --noEmit --strict";
    if let Err(reason) = command_available("node", &["--version"]) {
        return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
    }
    let Ok(project_root) = std::env::current_dir() else {
        return doctor::SdkReadiness::not_ready(
            "typescript",
            anchor,
            TOOLCHAIN,
            "failed to resolve the project directory",
        );
    };
    let Some(tsc) = typescript_compiler(&project_root, anchor) else {
        return doctor::SdkReadiness::not_ready(
            "typescript",
            anchor,
            TOOLCHAIN,
            "typescript compiler not found; install it in the project with `npm install --save-dev typescript` or provide `tsc` on PATH",
        );
    };
    let Ok(materialized) = materialize_artifact_group(anchor, artifacts, "typescript", None) else {
        return doctor::SdkReadiness::not_ready(
            "typescript",
            anchor,
            TOOLCHAIN,
            "failed to materialize generated TypeScript SDK for readiness",
        );
    };
    if let Err(reason) =
        link_typescript_node_modules(&project_root, anchor, &materialized.target_dir)
    {
        return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
    }
    let ts_files = artifacts
        .iter()
        .filter(|artifact| path_extension_is(&artifact.path, "ts"))
        .map(|artifact| materialized.root.join(&artifact.path))
        .collect::<Vec<_>>();
    if ts_files.is_empty() {
        return doctor::SdkReadiness::not_ready(
            "typescript",
            anchor,
            TOOLCHAIN,
            "generated TypeScript SDK contains no .ts files",
        );
    }
    if materialized.target_dir.join("package.json").is_file() {
        if !materialized.target_dir.join("tsconfig.json").is_file() {
            return doctor::SdkReadiness::not_ready(
                "typescript",
                anchor,
                TOOLCHAIN,
                "generated TypeScript package is missing tsconfig.json",
            );
        }
        // Prefer the package project build so doctor honors tsconfig paths/rootDir.
        if let Err(reason) = typescript_build(&tsc, &materialized.target_dir) {
            return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
        }
        if materialized.target_dir.join("tsconfig.esm.json").is_file() {
            if let Err(reason) =
                typescript_build_config(&tsc, &materialized.target_dir, "tsconfig.esm.json")
            {
                return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
            }
        }
        if let Err(reason) = validate_typescript_package_entrypoints(&materialized.target_dir) {
            return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
        }
        if command_available("npm", &["--version"]).is_ok() {
            if let Err(reason) = command_success_in(
                "npm",
                &["pack", "--dry-run", "--ignore-scripts"],
                &materialized.target_dir,
                &[],
            ) {
                return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
            }
        }
        return doctor::SdkReadiness::ready("typescript", anchor, TOOLCHAIN);
    }
    if let Err(reason) = typescript_typecheck(&tsc, &ts_files, &materialized.target_dir) {
        return doctor::SdkReadiness::not_ready("typescript", anchor, TOOLCHAIN, reason);
    }
    doctor::SdkReadiness::ready("typescript", anchor, TOOLCHAIN)
}

pub(crate) struct MaterializedTarget {
    pub(crate) root: PathBuf,
    pub(crate) target_dir: PathBuf,
}

impl Drop for MaterializedTarget {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Directory names never copied out of a real output tree.
///
/// Caches, virtualenvs and installed dependencies: none of them is a hand-owned companion the
/// generated package needs in order to import, and copying them would dominate the run.
const UNCOPIED_OUTPUT_DIRECTORIES: &[&str] = &[
    ".git",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    "__pycache__",
    "node_modules",
    "venv",
];

/// Copy a real output directory into the temp tree, skipping caches and anything that is not a
/// plain file or directory.
///
/// Symlinks are skipped rather than followed: the temp tree must stay a self-contained copy, and a
/// link out of the output directory would make it one that reaches back into the project.
pub(crate) fn copy_output_tree(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::create_dir_all(destination).map_err(|err| {
        format!(
            "failed to create readiness temp dir '{}': {err}",
            destination.display()
        )
    })?;
    let entries = std::fs::read_dir(source).map_err(|err| {
        format!(
            "failed to read the output directory '{}': {err}",
            source.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            format!(
                "failed to read the output directory '{}': {err}",
                source.display()
            )
        })?;
        let name = entry.file_name();
        let file_type = entry
            .file_type()
            .map_err(|err| format!("failed to inspect '{}': {err}", entry.path().display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if name
                .to_str()
                .is_some_and(|name| UNCOPIED_OUTPUT_DIRECTORIES.contains(&name))
            {
                continue;
            }
            copy_output_tree(&entry.path(), &destination.join(&name))?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), destination.join(&name))
                .map_err(|err| format!("failed to copy '{}': {err}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Write an artifact set into a fresh temp tree, optionally over a copy of the real output tree.
///
/// `seed` is the project's own output directory for `anchor`. When it is given and exists, the temp
/// tree starts as a copy of it and the artifacts are then written over that copy, so a package that
/// ships hand-owned companions beside its generated files still imports — while every generated file
/// is the one the pipeline produced on THIS run, because the artifacts are written last. When the
/// seed is absent (a target whose output has never been written) the copy is simply empty; there is
/// no second code path, only an emptier one.
///
/// Callers that answer *about the generated set itself* — `doctor`'s structural readiness — pass
/// `None`: seeding would let a file the pipeline never emitted decide the verdict.
pub(crate) fn materialize_artifact_group(
    anchor: &str,
    artifacts: &[gnr8_engine::sdk::Artifact],
    label: &str,
    seed: Option<&Path>,
) -> Result<MaterializedTarget, String> {
    let root = unique_doctor_temp_dir(label)?;
    let result = (|| {
        let target_dir = safe_temp_artifact_path(&root, anchor)?;
        if let Some(seed) = seed.filter(|seed| seed.is_dir()) {
            copy_output_tree(seed, &target_dir)?;
        }
        for artifact in artifacts {
            let path = safe_temp_artifact_path(&root, &artifact.path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "failed to create readiness temp dir '{}': {err}",
                        parent.display()
                    )
                })?;
            }
            std::fs::write(&path, &artifact.text).map_err(|err| {
                format!(
                    "failed to write readiness temp file '{}': {err}",
                    path.display()
                )
            })?;
        }
        Ok(MaterializedTarget {
            root: root.clone(),
            target_dir,
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&root);
    }
    result
}

fn unique_doctor_temp_dir(label: &str) -> Result<PathBuf, String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("system clock before Unix epoch: {err}"))?
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gnr8-doctor-readiness-{label}-{}-{nanos}-{sequence}",
        std::process::id(),
    ));
    std::fs::create_dir(&dir).map_err(|err| {
        format!(
            "failed to create readiness temp dir '{}': {err}",
            dir.display()
        )
    })?;
    Ok(dir)
}

pub(crate) fn safe_temp_artifact_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!("artifact path {rel:?} must be project-relative"));
    }
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "artifact path {rel:?} must not escape the project root"
        ));
    }
    Ok(root.join(path))
}

pub(crate) fn command_available(program: &str, args: &[&str]) -> Result<(), String> {
    command_success_in(program, args, Path::new("."), &[])
}

pub(crate) fn command_success_in(
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command
        .output()
        .map_err(|err| format!("failed to run `{}`: {err}", command_label(program, args)))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "`{}` failed: {}",
        command_label(program, args),
        command_output_excerpt(&output)
    ))
}

fn command_label(program: &str, args: &[&str]) -> String {
    if args.is_empty() {
        program.to_string()
    } else {
        format!("{program} {}", args.join(" "))
    }
}

pub(crate) fn command_output_excerpt(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    text_output_excerpt(&stderr, &stdout)
}

fn text_output_excerpt(stderr: &str, stdout: &str) -> String {
    const MAX_LINES: usize = 6;
    const HEAD_LINES: usize = 3;
    const TAIL_LINES: usize = 2;

    let lines = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return "command exited non-zero without output".to_string();
    }
    if lines.len() <= MAX_LINES {
        return lines.join(" | ");
    }

    lines
        .iter()
        .take(HEAD_LINES)
        .copied()
        .chain(std::iter::once("…"))
        .chain(
            lines
                .iter()
                .skip(lines.len().saturating_sub(TAIL_LINES))
                .copied(),
        )
        .collect::<Vec<_>>()
        .join(" | ")
}

fn python_compile(files: &[PathBuf]) -> Result<(), String> {
    let args = std::iter::once("-m".to_string())
        .chain(std::iter::once("py_compile".to_string()))
        .chain(files.iter().map(|path| path.to_string_lossy().into_owned()))
        .collect::<Vec<_>>();
    let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    command_success_in("python3", &arg_refs, Path::new("."), &[])
}

fn python_import_package_result(package_dir: &Path) -> Result<Vec<String>, String> {
    let init = package_dir.join("__init__.py");
    if !init.is_file() {
        return Err("generated Python SDK is missing __init__.py".to_string());
    }
    let code = "\
import importlib.util
import sys
import warnings
init_path = sys.argv[1]
package_dir = sys.argv[2]
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    spec = importlib.util.spec_from_file_location(
        'gnr8_sdk_check',
        init_path,
        submodule_search_locations=[package_dir],
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    assert spec.loader is not None
    spec.loader.exec_module(module)
    for item in caught:
        print(f'WARNING:{item.category.__name__}:{item.message}', file=sys.stderr)
";
    let init_arg = init.to_string_lossy().into_owned();
    let dir_arg = package_dir.to_string_lossy().into_owned();
    let mut command = Command::new("python3");
    command
        .args(["-c", code, &init_arg, &dir_arg])
        .env("PYTHONWARNINGS", "default")
        .current_dir(package_dir.parent().unwrap_or_else(|| Path::new(".")));
    let output = command
        .output()
        .map_err(|err| format!("failed to import generated Python SDK: {err}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "importing generated Python SDK failed: {}",
            command_output_excerpt(&output)
        ));
    }
    let warnings = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("WARNING:"))
        .map(|line| {
            if line.contains("allow_population_by_field_name") {
                "Pydantic emitted configuration deprecation warnings".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>();
    let mut unique = Vec::new();
    for warning in warnings {
        if !unique.contains(&warning) {
            unique.push(warning);
        }
    }
    Ok(unique)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypeScriptCompiler {
    NodeScript(PathBuf),
    Executable(String),
}

pub(crate) fn typescript_compiler(project_root: &Path, anchor: &str) -> Option<TypeScriptCompiler> {
    let output_dir = safe_temp_artifact_path(project_root, anchor).ok()?;
    if let Some(path) = local_typescript_compiler(&output_dir) {
        return Some(TypeScriptCompiler::NodeScript(path));
    }
    if command_available("tsc", &["--version"]).is_ok() {
        return Some(TypeScriptCompiler::Executable("tsc".to_string()));
    }
    let development_sidecar = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tsextract")
        .join("node_modules")
        .join("typescript")
        .join("lib")
        .join("tsc.js");
    development_sidecar
        .is_file()
        .then_some(TypeScriptCompiler::NodeScript(development_sidecar))
}

pub(crate) fn link_typescript_node_modules(
    project_root: &Path,
    anchor: &str,
    materialized_target: &Path,
) -> Result<(), String> {
    let output_dir = safe_temp_artifact_path(project_root, anchor)?;
    let Some(source) = local_node_modules(&output_dir) else {
        return Ok(());
    };
    let destination = materialized_target.join("node_modules");
    if destination.exists() {
        return Ok(());
    }
    symlink_directory(&source, &destination).map_err(|err| {
        format!(
            "failed to make installed TypeScript dependencies available to readiness checks: {err}"
        )
    })
}

fn local_node_modules(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .map(|root| root.join("node_modules"))
        .find(|path| path.is_dir())
}

#[cfg(unix)]
fn symlink_directory(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, destination)
}

#[cfg(windows)]
fn symlink_directory(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(source, destination)
}

fn local_typescript_compiler(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .map(|root| {
            root.join("node_modules")
                .join("typescript")
                .join("lib")
                .join("tsc.js")
        })
        .find(|path| path.is_file())
}

pub(crate) fn run_typescript_compiler(
    compiler: &TypeScriptCompiler,
    args: &[String],
    cwd: &Path,
) -> Result<(), String> {
    match compiler {
        TypeScriptCompiler::NodeScript(path) => {
            let mut node_args = vec![path.to_string_lossy().into_owned()];
            node_args.extend_from_slice(args);
            let arg_refs = node_args.iter().map(String::as_str).collect::<Vec<_>>();
            command_success_in("node", &arg_refs, cwd, &[])
        }
        TypeScriptCompiler::Executable(program) => {
            let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
            command_success_in(program, &arg_refs, cwd, &[])
        }
    }
}

fn typescript_typecheck(
    compiler: &TypeScriptCompiler,
    files: &[PathBuf],
    cwd: &Path,
) -> Result<(), String> {
    let mut args = vec![
        "--noEmit".to_string(),
        "--strict".to_string(),
        "--lib".to_string(),
        "es2022,dom".to_string(),
    ];
    args.extend(files.iter().map(|path| path.to_string_lossy().into_owned()));
    run_typescript_compiler(compiler, &args, cwd)
}

fn typescript_build(compiler: &TypeScriptCompiler, cwd: &Path) -> Result<(), String> {
    typescript_build_config(compiler, cwd, "tsconfig.json")
}

fn typescript_build_config(
    compiler: &TypeScriptCompiler,
    cwd: &Path,
    config: &str,
) -> Result<(), String> {
    run_typescript_compiler(
        compiler,
        &["--project".to_string(), config.to_string()],
        cwd,
    )
}

fn validate_typescript_package_entrypoints(package_dir: &Path) -> Result<(), String> {
    let package_path = package_dir.join("package.json");
    let text = std::fs::read_to_string(&package_path)
        .map_err(|err| format!("failed to read '{}': {err}", package_path.display()))?;
    let package: serde_json::Value = serde_json::from_str(&text)
        .map_err(|err| format!("invalid generated package.json: {err}"))?;
    let main = package
        .get("main")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "generated package.json is missing string entrypoint main".to_string())?;
    let declarations = if let Some(types) = package.get("types") {
        (
            "types",
            types.as_str().ok_or_else(|| {
                "generated package.json entrypoint types must be a string".to_string()
            })?,
        )
    } else {
        let typings = package.get("typings").ok_or_else(|| {
            "generated package.json is missing string entrypoint types or typings".to_string()
        })?;
        (
            "typings",
            typings.as_str().ok_or_else(|| {
                "generated package.json entrypoint typings must be a string".to_string()
            })?,
        )
    };
    let mut entrypoints = vec![
        ("main".to_string(), main),
        (declarations.0.to_string(), declarations.1),
    ];
    if let Some(module) = package.get("module") {
        entrypoints.push((
            "module".to_string(),
            module.as_str().ok_or_else(|| {
                "generated package.json entrypoint module must be a string".to_string()
            })?,
        ));
    }
    if let Some(exports_root) = package.get("exports") {
        let (exports, label_prefix) = match exports_root {
            serde_json::Value::Object(root) if root.contains_key(".") => (&root["."], "exports[.]"),
            serde_json::Value::Object(_) | serde_json::Value::String(_) => {
                (exports_root, "exports")
            }
            _ => {
                return Err(
                    "generated package.json entrypoint exports must be a string or object"
                        .to_string(),
                );
            }
        };
        if let Some(relative) = exports.as_str() {
            entrypoints.push((label_prefix.to_string(), relative));
        } else if let Some(exports) = exports.as_object() {
            let mut recognized = false;
            for key in ["types", "import", "require", "default"] {
                if let Some(value) = exports.get(key) {
                    let label = format!("{label_prefix}.{key}");
                    let relative = value.as_str().ok_or_else(|| {
                        format!("generated package.json entrypoint {label} must be a string")
                    })?;
                    entrypoints.push((label, relative));
                    recognized = true;
                }
            }
            if !recognized {
                return Err(format!(
                    "generated package.json {label_prefix} has no supported string entrypoints"
                ));
            }
        } else {
            return Err(format!(
                "generated package.json entrypoint {label_prefix} must be a string or object"
            ));
        }
    }

    for (label, relative) in entrypoints {
        let relative = Path::new(relative.strip_prefix("./").unwrap_or(relative));
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "generated package.json entrypoint {label} is not a safe relative path: {}",
                relative.display()
            ));
        }
        if !package_dir.join(relative).is_file() {
            return Err(format!(
                "generated package.json entrypoint {label} does not exist after build: {}",
                relative.display()
            ));
        }
    }
    Ok(())
}

/// Run `gnr8 doctor`: a health aggregator that runs the user's `.gnr8/` pipeline once and reports its
/// diagnostics + drift (HARD-01 / D-01, D-02). Mirrors `run_check`'s shell-vs-decision split (this is
/// the impure shell; the pure grouping + exit policy lives in [`doctor::DoctorReport`]).
///
/// Collects three lifecycle facts (`.gnr8/` present, the DETECTED source-language toolchain present via
/// one `analyze::source_toolchain` decision, the pipeline runs), and —
/// when the pipeline runs cleanly — its diagnostics and the dry-run drift plan. A pipeline failure (a
/// compile error, a missing toolchain) is REPORTED as a finding, never `?`/unwrap'd into a crash
/// (Pitfall 4 / D-02). Prints the human report or `--json`, then exits non-zero ONLY on an actionable
/// problem (mirrors `run_check`).
fn run_doctor(policy: WorkerPolicy, output: Output) -> Result<()> {
    let root = project_root()?;
    let initialized = gnr8_engine::workspace::manifest_path(&root).is_file();
    let initial_source_probe = probe_source_lang_toolchain(&root);

    // Run the pipeline once. Its `Err` IS the "pipeline broken" finding (do NOT `?`); on success we
    // get the diagnostics and can compute drift from its artifacts. Both degrade gracefully.
    let total_start = Instant::now();
    let (run, mut pipeline_error) = if initialized {
        output.progress("doctor: running pipeline");
        match doctor_pipeline(&root, policy) {
            Ok(run) => (Some(run), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        }
    } else {
        (None, None)
    };
    let pipeline_ran = run.is_some();
    let input_roots = run
        .as_ref()
        .map(|run| run.input_roots.clone())
        .unwrap_or_default();
    let (language, source_present) =
        reconcile_doctor_source_probe(&root, initial_source_probe, pipeline_ran, &input_roots);
    let diagnostics = run.as_ref().map(|run| run.outcome.diagnostics.clone());
    let output_anchors = run
        .as_ref()
        .map(|run| run.outcome.output_anchors.clone())
        .unwrap_or_default();
    let sdk_readiness = run
        .as_ref()
        .map(|run| collect_sdk_readiness(&run.outcome))
        .unwrap_or_default();
    let cache_store = cache_store().map(|store| store.root().to_string_lossy().into_owned());
    let drift = match run.as_ref() {
        Some(run) => match gnr8_engine::lifecycle::plan_only(&root, &run.outcome.artifacts) {
            Ok(plan) => Some(plan),
            Err(error) => {
                pipeline_error = Some(format!("output drift planning failed: {error:#}"));
                None
            }
        },
        None => None,
    };

    let report = doctor::DoctorReport::assemble(
        initialized,
        source_present,
        &language,
        pipeline_ran,
        diagnostics,
        drift.as_ref(),
    )
    .with_pipeline_error(pipeline_error)
    .with_sdk_readiness(sdk_readiness)
    .with_runtime(
        doctor::DoctorRuntime {
            binary_path: std::env::current_exe()
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
            resource_dir: Some(
                gnr8_engine::resource::resource_dir()?
                    .to_string_lossy()
                    .into_owned(),
            ),
            cache_store,
            output_anchors,
        },
        doctor::DoctorTimings {
            total: duration_ms(total_start.elapsed()),
        },
    );

    if output.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.render_human());
        output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
    }

    if report.has_actionable_problem() {
        // Deliberate non-zero exit so `gnr8 doctor` is a usable CI gate (mirrors run_check). The
        // informational analysis WARNs do NOT contribute to this (Pitfall 1).
        std::process::exit(1);
    }
    Ok(())
}

/// What `doctor` needs from one pipeline run: the outcome, plus the source input roots it can probe
/// the language toolchain from.
struct DoctorRun {
    outcome: gnr8_engine::pipeline::PipelineOutcome,
    input_roots: Vec<String>,
}

/// Run the project's pipeline once for `doctor`, keeping the plan's declared source roots.
fn doctor_pipeline(root: &Path, policy: WorkerPolicy) -> Result<DoctorRun, gnr8_engine::CoreError> {
    let store = cache_store();
    let mut session = gnr8_engine::worker::WorkerSession::start(root, policy, store.as_ref())?;
    let plan = session.plan().clone();
    let cx = gnr8_engine::sdk::Cx::new(root.to_path_buf());
    let input_roots = gnr8_engine::pipeline::source_input_roots(&plan, &cx);
    let outcome = gnr8_engine::pipeline::run(&plan, &cx, &mut session, store.as_ref())?;
    session.shutdown()?;
    Ok(DoctorRun {
        outcome,
        input_roots,
    })
}

/// Validate every readiness target the pipeline's targets declared.
fn collect_sdk_readiness(
    outcome: &gnr8_engine::pipeline::PipelineOutcome,
) -> Vec<doctor::SdkReadiness> {
    outcome
        .readiness_targets
        .iter()
        .map(|target| {
            let artifacts = artifacts_for_readiness(&outcome.artifacts, target);
            readiness_for_target(target, &artifacts)
        })
        .collect()
}

/// The artifacts that belong to one readiness target's output path.
fn artifacts_for_readiness(
    artifacts: &[gnr8_engine::sdk::Artifact],
    target: &gnr8_engine::sdk::ReadinessTarget,
) -> Vec<gnr8_engine::sdk::Artifact> {
    let output_path = target.output_path.trim_end_matches('/');
    let prefix = format!("{output_path}/");
    artifacts
        .iter()
        .filter(|artifact| artifact.path == output_path || artifact.path.starts_with(&prefix))
        .cloned()
        .collect()
}

/// Run `gnr8 watch [--debounce-ms N]`: run an initial COLD regeneration (so the cold-latency scenario is
/// measured and the outputs are current), print a startup line, then enter the debounced watch loop
/// (WATCH-02/03). The loop watches the project's Go sources AND `.gnr8/src/` (so editing the pipeline
/// re-runs it), filters out gnr8's own output writes (no self-loop), and times each regeneration. Ctrl-C
/// exits with code 0; a missing `.gnr8/` or a pipeline error flows through the anyhow boundary — never a
/// panic (D-09 / RUST-04).
fn run_watch(debounce_ms: u64, policy: WorkerPolicy, output: Output) -> Result<()> {
    // Floor the debounce window at a small minimum (IN-04): `--debounce-ms 0` would create a
    // zero-window debouncer that defeats burst-coalescing and amplifies the delete/rename edge case.
    const MIN_DEBOUNCE_MS: u64 = 10;

    let root = project_root()?;

    if !output.json {
        output.progress(format!(
            "watch: {} (sources + .gnr8/src, Ctrl-C to stop)",
            root.display()
        ));
    }

    // The COLD scenario: an initial regeneration ensures outputs are current and measures cold latency.
    let store = cache_store();
    watch::cold_regenerate(&root, policy, store.as_ref(), output.json, output.verbose)?;

    let debounce = std::time::Duration::from_millis(debounce_ms.max(MIN_DEBOUNCE_MS));
    watch::run(
        &root,
        debounce,
        policy,
        store.as_ref(),
        output.json,
        output.verbose,
    )
}

/// Build the API graph for an `inspect` subcommand, render it (table or `--json`), and print it.
///
/// With no path, inspect runs the same pipeline generation does, through transforms only, so source package
/// filters, transforms, and resource/toolchain resolution match `generate`/`check`. An explicit path
/// requests direct source inspection.
fn run_inspect(action: &InspectAction, policy: WorkerPolicy, output: Output) -> Result<()> {
    let total_start = Instant::now();
    let rendered = match action {
        InspectAction::Routes { path } => {
            let graph = inspect_graph(path.as_deref(), policy, output)?;
            render::render_routes(&graph, output.json)?
        }
        InspectAction::Schemas { path } => {
            let graph = inspect_graph(path.as_deref(), policy, output)?;
            render::render_schemas(&graph, output.json)?
        }
        InspectAction::Graph { path } => {
            let graph = inspect_graph(path.as_deref(), policy, output)?;
            render::render_graph(&graph, output.json)?
        }
    };
    print!("{rendered}");
    output.verbose(format!("total: {}", fmt_duration(total_start.elapsed())));
    Ok(())
}

fn inspect_graph(
    path: Option<&str>,
    policy: WorkerPolicy,
    output: Output,
) -> Result<gnr8_engine::graph::ApiGraph> {
    if let Some(path) = path {
        output.verbose(format!("inspect: analyzing source path directly: {path}"));
        return Ok(gnr8_engine::analyze::build_graph(path)?);
    }

    let root = project_root()?;
    if gnr8_engine::workspace::manifest_path(&root).is_file() {
        output.verbose(format!(
            "inspect: using .gnr8 pipeline at {}",
            root.display()
        ));
        return Ok(gnr8_engine::worker::inspect_pipeline(
            &root,
            policy,
            cache_store().as_ref(),
        )?);
    }
    bail!("no .gnr8 pipeline found; run `gnr8 init` or pass a source path to `gnr8 inspect`")
}

fn lifecycle_summary(outcome: &gnr8_engine::lifecycle::GenerateOutcome) -> String {
    format!(
        "{} written, {} unchanged, {} deleted, {} skipped",
        outcome.written.len(),
        outcome.unchanged.len(),
        outcome.deleted.len(),
        outcome.skipped.len()
    )
}

/// How many left-out model ids a note names without `-v`.
const UNREACHED_MODELS_NAMED: usize = 5;

/// One `note:` per SDK target that leaves models out and whose output this run changed.
///
/// An SDK emits only the models its operations and declared roots reach. A project that relied on
/// every model being emitted sees its files change with no word of why, so the run that changes a
/// target's output names what it left out and the two ways to keep a model. A run that changes
/// nothing under the target stays quiet, which keeps a repeated `generate` silent. Pure, so the
/// wording is testable without running a pipeline.
fn unreached_model_notes(
    unreached: &[gnr8_engine::pipeline::UnreachedModels],
    written: &[String],
    deleted: &[String],
    all: bool,
) -> Vec<String> {
    unreached
        .iter()
        .filter(|target| {
            let dir = target.dir.trim_start_matches("./").trim_end_matches('/');
            let prefix = format!("{dir}/");
            written.iter().chain(deleted).any(|path| path.starts_with(&prefix))
        })
        .map(|target| {
            let count = target.schemas.len();
            let shown = if all { count } else { count.min(UNREACHED_MODELS_NAMED) };
            let mut names = target.schemas[..shown].join(", ");
            if shown < count {
                names = format!("{names}, and {} more (-v lists them)", count - shown);
            }
            let noun = if count == 1 { "model" } else { "models" };
            format!(
                "note: {} ({}) emits only the models its operations reach and leaves out {count} {noun}: {names}. \
                 Keep one with `.model_root(\"<schema id>\")`, or every one with `.all_models()`.",
                target.target, target.dir
            )
        })
        .collect()
}

pub(crate) fn print_diagnostics(output: Output, diagnostics: &[gnr8_engine::graph::Diagnostic]) {
    if diagnostics.is_empty() || output.json {
        return;
    }
    if output.verbose == 0 {
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            diagnostic_summary(&diagnostic_counts(diagnostics))
        );
        return;
    }
    for diag in diagnostics {
        let _ = writeln!(
            std::io::stderr(),
            "{} [{}]: {} ({}:{})",
            diag.severity,
            diag.code,
            diag.message,
            diag.file,
            diag.line
        );
    }
}

/// The one-line diagnostic summary printed without `-v`.
///
/// Error-severity diagnostics get their own count and their own verdict. A run that reports
/// hundreds of them is not a run with "some diagnostics" — extraction did not describe the API,
/// and the reader has to be told so by the line they actually see. Pure, so the wording is
/// testable without running a pipeline.
fn diagnostic_summary(counts: &DiagnosticCounts) -> String {
    let total = counts.total;
    if counts.error > 0 {
        return format!(
            "error: {total} pipeline diagnostics, {} of them ERROR — extraction is incomplete; \
             run with -v for the list, or `gnr8 doctor` to fail on them",
            counts.error
        );
    }
    if counts.warn > 0 {
        return format!(
            "warning: {total} pipeline diagnostics, {} of them WARN (run with -v for details)",
            counts.warn
        );
    }
    format!("info: {total} pipeline diagnostics (run with -v for details)")
}

pub(crate) fn diagnostic_counts(
    diagnostics: &[gnr8_engine::graph::Diagnostic],
) -> DiagnosticCounts {
    let info = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity.eq_ignore_ascii_case("INFO"))
        .count();
    let warn = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity.eq_ignore_ascii_case("WARN"))
        .count();
    let error = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity.eq_ignore_ascii_case("ERROR"))
        .count();
    DiagnosticCounts {
        total: diagnostics.len(),
        info,
        warn,
        error,
    }
}

pub(crate) fn duration_ms(duration: Duration) -> u128 {
    duration.as_millis()
}

pub(crate) fn fmt_duration(duration: Duration) -> String {
    let millis = duration.as_secs_f64() * 1000.0;
    if millis < 10.0 {
        format!("{millis:.1} ms")
    } else {
        format!("{millis:.0} ms")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{
        diagnostic_counts, diagnostic_summary, link_typescript_node_modules, local_node_modules,
        local_typescript_compiler, materialize_artifact_group, readiness_for_target,
        reconcile_doctor_source_probe, text_output_excerpt, typescript_compiler,
        unreached_model_notes, validate_typescript_package_entrypoints, MaterializedTarget,
        TypeScriptCompiler,
    };
    use gnr8_engine::graph::{Diagnostic, DiagnosticCategory, SourceSpan};
    use gnr8_engine::sdk::{Artifact, ReadinessKind, ReadinessTarget};
    use std::path::PathBuf;

    fn temp_root(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("gnr8-doctor-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn left_out(dir: &str, count: usize) -> gnr8_engine::pipeline::UnreachedModels {
        gnr8_engine::pipeline::UnreachedModels {
            target: "TsSdk".to_string(),
            dir: dir.to_string(),
            schemas: (0..count).map(|n| format!("Model{n}")).collect(),
        }
    }

    #[test]
    fn a_note_names_left_out_models_only_when_the_run_changed_that_target() {
        let unreached = [left_out("./sdks/ts/", 2), left_out("sdks/go", 1)];
        let notes = unreached_model_notes(
            &unreached,
            &[],
            &["sdks/ts/src/models.ts".to_string()],
            false,
        );
        assert_eq!(
            notes,
            ["note: TsSdk (./sdks/ts/) emits only the models its operations reach and leaves out 2 \
              models: Model0, Model1. Keep one with `.model_root(\"<schema id>\")`, or every one \
              with `.all_models()`."]
        );
        assert_eq!(
            unreached_model_notes(&unreached, &["sdks/tsx/a.ts".to_string()], &[], false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_note_names_five_left_out_models_and_every_one_under_verbose() {
        let unreached = [left_out("sdks/ts", 7)];
        let written = ["sdks/ts/src/models.ts".to_string()];
        let short = unreached_model_notes(&unreached, &written, &[], false);
        assert!(
            short[0].contains("Model4, and 2 more (-v lists them)."),
            "{}",
            short[0]
        );
        let full = unreached_model_notes(&unreached, &written, &[], true);
        assert!(full[0].contains("Model5, Model6. Keep"), "{}", full[0]);
    }

    #[test]
    fn doctor_source_probe_uses_pipeline_input_roots_when_pipeline_runs() {
        let root = temp_root("input-roots");
        let src = root.join("service");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("app.py"), "def app():\n    pass\n").unwrap();

        let (language, present) = reconcile_doctor_source_probe(
            &root,
            ("unknown".to_string(), false),
            true,
            &["service".to_string()],
        );

        assert_eq!(language, "python");
        assert!(present);
    }

    #[test]
    fn doctor_source_probe_treats_successful_pipeline_as_configured_source() {
        let root = temp_root("configured");
        let (language, present) =
            reconcile_doctor_source_probe(&root, ("unknown".to_string(), false), true, &[]);

        assert_eq!(language, "configured");
        assert!(present);
    }

    /// The line a reader actually sees without `-v` must say when extraction failed.
    ///
    /// It used to say "warning: 240 pipeline diagnostics" whether those were 240 lossy-pattern
    /// notes or 240 packages that did not load, so a run that described nothing read exactly like
    /// a healthy one. Issue #67 took a manual diff of the committed output to discover which it
    /// had been.
    #[test]
    fn the_summary_line_calls_out_error_diagnostics() {
        let summary = diagnostic_summary(&super::DiagnosticCounts {
            total: 240,
            info: 0,
            warn: 0,
            error: 240,
        });
        assert!(summary.starts_with("error: "), "{summary}");
        assert!(summary.contains("240 pipeline diagnostics"), "{summary}");
        assert!(summary.contains("240 of them ERROR"), "{summary}");
        assert!(summary.contains("extraction is incomplete"), "{summary}");
        assert!(summary.contains("gnr8 doctor"), "{summary}");
    }

    /// An error among warnings still sets the verdict: one package that did not load makes the
    /// whole extraction incomplete, however many ordinary notes accompany it.
    #[test]
    fn one_error_among_warnings_sets_the_verdict() {
        let summary = diagnostic_summary(&super::DiagnosticCounts {
            total: 12,
            info: 3,
            warn: 8,
            error: 1,
        });
        assert!(summary.starts_with("error: "), "{summary}");
        assert!(summary.contains("1 of them ERROR"), "{summary}");
    }

    /// Warnings and notes keep their own, quieter verdicts — an INFO-only run is not a warning.
    #[test]
    fn warnings_and_notes_keep_their_own_verdict() {
        let warned = diagnostic_summary(&super::DiagnosticCounts {
            total: 4,
            info: 1,
            warn: 3,
            error: 0,
        });
        assert!(warned.starts_with("warning: "), "{warned}");
        assert!(warned.contains("3 of them WARN"), "{warned}");

        let noted = diagnostic_summary(&super::DiagnosticCounts {
            total: 2,
            info: 2,
            warn: 0,
            error: 0,
        });
        assert!(noted.starts_with("info: "), "{noted}");
    }

    #[test]
    fn diagnostic_counts_report_all_supported_severities() {
        let diagnostic = |severity| {
            Diagnostic::new(
                "source.test",
                DiagnosticCategory::Source,
                severity,
                "test",
                SourceSpan {
                    file: "src/service.go".to_string(),
                    start_line: 1,
                    end_line: 1,
                },
            )
        };
        let counts =
            diagnostic_counts(&[diagnostic("INFO"), diagnostic("WARN"), diagnostic("ERROR")]);

        assert_eq!(
            (counts.total, counts.info, counts.warn, counts.error),
            (3, 1, 1, 1)
        );
    }

    #[test]
    fn declared_openapi_readiness_requires_the_exact_artifact() {
        let readiness = readiness_for_target(
            &ReadinessTarget::new(ReadinessKind::OpenApi, "generated/openapi.yaml"),
            &[Artifact::new(
                "generated/other.yaml",
                "openapi: 3.1.0\ninfo:\n  title: Other\n  version: 1.0.0\npaths: {}\n",
            )],
        );

        assert_eq!(readiness.status, "not_ready");
        assert!(readiness.reason.contains("did not emit its artifact"));
    }

    #[test]
    fn typescript_compiler_resolves_from_project_node_modules() {
        let root = temp_root("project-tsc");
        let compiler = root.join("node_modules/typescript/lib/tsc.js");
        std::fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        std::fs::write(&compiler, "// test compiler").unwrap();
        let nested = root.join("packages/sdk");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(local_typescript_compiler(&nested), Some(compiler));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_compiler_prefers_the_generated_package_install() {
        let root = temp_root("output-tsc");
        let compiler = root.join("generated/sdk/node_modules/typescript/lib/tsc.js");
        std::fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        std::fs::write(&compiler, "// test compiler").unwrap();

        assert_eq!(
            typescript_compiler(&root, "generated/sdk"),
            Some(TypeScriptCompiler::NodeScript(compiler))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_readiness_reuses_installed_package_dependencies() {
        let root = temp_root("output-dependencies");
        let dependency = root.join("node_modules/example-package/index.d.ts");
        std::fs::create_dir_all(dependency.parent().unwrap()).unwrap();
        std::fs::write(&dependency, "export {};\n").unwrap();
        let materialized = root.join("materialized");
        std::fs::create_dir_all(&materialized).unwrap();

        assert_eq!(
            local_node_modules(&root.join("generated/sdk")),
            Some(root.join("node_modules"))
        );
        link_typescript_node_modules(&root, "generated/sdk", &materialized).unwrap();
        assert!(materialized
            .join("node_modules/example-package/index.d.ts")
            .is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn materializing_over_the_real_output_tree_keeps_companions_and_overwrites_generated_files() {
        let root = temp_root("materialize-seed");
        let output = root.join("generated/sdk");
        std::fs::create_dir_all(output.join("__pycache__")).unwrap();
        std::fs::create_dir_all(output.join(".venv/lib")).unwrap();
        std::fs::create_dir_all(output.join("node_modules/left-pad")).unwrap();
        std::fs::write(output.join("exceptions_user.py"), "MARKER = 1\n").unwrap();
        std::fs::write(output.join("__init__.py"), "stale\n").unwrap();
        std::fs::write(output.join("__pycache__/stale.pyc"), "cache").unwrap();
        std::fs::write(output.join(".venv/lib/site.py"), "venv").unwrap();
        std::fs::write(output.join("node_modules/left-pad/index.js"), "dep").unwrap();

        let artifacts = vec![Artifact::new("generated/sdk/__init__.py", "fresh\n")];
        let materialized =
            materialize_artifact_group("generated/sdk", &artifacts, "seed", Some(&output)).unwrap();

        // The hand-owned companion comes along, so the generated package can import it.
        assert!(materialized.target_dir.join("exceptions_user.py").is_file());
        // The fresh artifact wins over the file already on disk.
        assert_eq!(
            std::fs::read_to_string(materialized.target_dir.join("__init__.py")).unwrap(),
            "fresh\n"
        );
        // Caches, virtualenvs and installed dependencies stay behind.
        assert!(!materialized.target_dir.join("__pycache__").exists());
        assert!(!materialized.target_dir.join(".venv").exists());
        assert!(!materialized.target_dir.join("node_modules").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn materializing_without_a_seed_writes_only_the_generated_artifacts() {
        let root = temp_root("materialize-no-seed");
        let output = root.join("generated/sdk");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("exceptions_user.py"), "MARKER = 1\n").unwrap();

        let artifacts = vec![Artifact::new("generated/sdk/__init__.py", "fresh\n")];
        let materialized =
            materialize_artifact_group("generated/sdk", &artifacts, "no-seed", None).unwrap();

        assert!(materialized.target_dir.join("__init__.py").is_file());
        assert!(!materialized.target_dir.join("exceptions_user.py").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_package_entrypoints_must_exist_after_build() {
        let root = temp_root("package-entrypoints");
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::write(root.join("dist/index.js"), "exports.answer = 42;\n").unwrap();
        std::fs::write(
            root.join("dist/index.d.ts"),
            "export declare const answer: number;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
  "main": "./dist/index.js",
  "types": "./dist/index.d.ts",
  "exports": {
    ".": {
      "types": "./dist/index.d.ts",
      "import": "./dist/index.js",
      "require": "./dist/index.js",
      "default": "./dist/index.js"
    }
  }
}"#,
        )
        .unwrap();

        assert!(validate_typescript_package_entrypoints(&root).is_ok());
        std::fs::remove_file(root.join("dist/index.js")).unwrap();
        let err = validate_typescript_package_entrypoints(&root).unwrap_err();
        assert!(err.contains("does not exist after build"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_package_accepts_typings_without_exports() {
        let root = temp_root("package-typings");
        std::fs::create_dir_all(root.join("dist/esm")).unwrap();
        std::fs::write(root.join("dist/index.js"), "exports.answer = 42;\n").unwrap();
        std::fs::write(
            root.join("dist/esm/index.js"),
            "export const answer = 42;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("dist/index.d.ts"),
            "export declare const answer: number;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
  "main": "./dist/index.js",
  "typings": "./dist/index.d.ts",
  "module": "./dist/esm/index.js"
}"#,
        )
        .unwrap();

        assert!(validate_typescript_package_entrypoints(&root).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_package_rejects_non_string_optional_entrypoint() {
        let root = temp_root("package-invalid-module");
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::write(root.join("dist/index.js"), "exports.answer = 42;\n").unwrap();
        std::fs::write(
            root.join("dist/index.d.ts"),
            "export declare const answer: number;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
  "main": "./dist/index.js",
  "types": "./dist/index.d.ts",
  "module": false
}"#,
        )
        .unwrap();

        let err = validate_typescript_package_entrypoints(&root).unwrap_err();

        assert!(err.contains("module must be a string"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_package_rejects_unsupported_exports_shape() {
        let root = temp_root("package-invalid-exports");
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::write(root.join("dist/index.js"), "exports.answer = 42;\n").unwrap();
        std::fs::write(
            root.join("dist/index.d.ts"),
            "export declare const answer: number;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
  "main": "./dist/index.js",
  "types": "./dist/index.d.ts",
  "exports": {
    ".": {
      "browser": "./dist/index.js"
    }
  }
}"#,
        )
        .unwrap();

        let err = validate_typescript_package_entrypoints(&root).unwrap_err();

        assert!(err.contains("no supported string entrypoints"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typescript_package_rejects_invalid_top_level_exports() {
        let root = temp_root("package-invalid-root-exports");
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::write(root.join("dist/index.js"), "exports.answer = 42;\n").unwrap();
        std::fs::write(
            root.join("dist/index.d.ts"),
            "export declare const answer: number;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
  "main": "./dist/index.js",
  "types": "./dist/index.d.ts",
  "exports": false
}"#,
        )
        .unwrap();

        let err = validate_typescript_package_entrypoints(&root).unwrap_err();

        assert!(err.contains("exports must be a string or object"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn materialized_readiness_target_cleans_its_temp_tree() {
        let root = temp_root("materialized-cleanup");
        let target_dir = root.join("sdk");
        std::fs::create_dir_all(&target_dir).unwrap();
        drop(MaterializedTarget {
            root: root.clone(),
            target_dir,
        });

        assert!(!root.exists());
    }

    #[test]
    fn command_output_excerpt_keeps_the_actionable_end_of_a_traceback() {
        let stderr = "\
Traceback (most recent call last):
  File \"<string>\", line 1, in <module>
  File \"generated/sdk/models.py\", line 5, in <module>
    from pydantic import BaseModel
ModuleNotFoundError: No module named 'pydantic'
";

        assert_eq!(
            text_output_excerpt(stderr, ""),
            "Traceback (most recent call last): | File \"<string>\", line 1, in <module> | \
File \"generated/sdk/models.py\", line 5, in <module> | from pydantic import BaseModel | \
ModuleNotFoundError: No module named 'pydantic'"
        );
    }

    #[test]
    fn command_output_excerpt_bounds_long_subprocess_output() {
        let stderr = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";

        assert_eq!(
            text_output_excerpt(stderr, ""),
            "one | two | three | … | seven | eight"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn distinct_report_outputs_rejects_identical_or_aliased_paths() {
        use super::check_distinct_report_outputs;
        use std::path::Path;

        let root = temp_root("changes-output-collision");
        std::fs::create_dir_all(root.join("sub/nested")).unwrap();

        assert!(check_distinct_report_outputs(
            Some(Path::new("report.md")),
            Some(Path::new("report.json")),
            &root,
        )
        .is_ok());

        let empty = check_distinct_report_outputs(Some(Path::new("")), None, &root)
            .expect_err("empty output path must be rejected");
        assert!(empty.to_string().contains("must not be empty"), "{empty}");

        let same = check_distinct_report_outputs(
            Some(Path::new("report.out")),
            Some(Path::new("./sub/../report.out")),
            &root,
        )
        .expect_err("equivalent lexical paths must be rejected");
        assert!(
            same.to_string().contains("resolve to the same file"),
            "{same}"
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("sub"), root.join("link")).unwrap();
            let linked = check_distinct_report_outputs(
                Some(Path::new("sub/report.out")),
                Some(Path::new("link/report.out")),
                &root,
            )
            .expect_err("symlinked parent alias must be rejected");
            assert!(
                linked.to_string().contains("resolve to the same file"),
                "{linked}"
            );

            let nested_missing = check_distinct_report_outputs(
                Some(Path::new("sub/nonexistent/report.out")),
                Some(Path::new("link/nonexistent/report.out")),
                &root,
            )
            .expect_err("symlinked ancestor with nonexistent subdir must be rejected");
            assert!(
                nested_missing
                    .to_string()
                    .contains("resolve to the same file"),
                "{nested_missing}"
            );

            std::os::unix::fs::symlink(root.join("sub/nested"), root.join("deep-link")).unwrap();
            let symlink_dotdot = check_distinct_report_outputs(
                Some(Path::new("sub/report.out")),
                Some(Path::new("deep-link/../report.out")),
                &root,
            )
            .expect_err("symlink followed by .. must resolve through target before collapsing");
            assert!(
                symlink_dotdot
                    .to_string()
                    .contains("resolve to the same file"),
                "{symlink_dotdot}"
            );

            std::os::unix::fs::symlink(Path::new("dangling-target.out"), root.join("dangling.out"))
                .unwrap();
            let dangling = check_distinct_report_outputs(
                Some(Path::new("dangling.out")),
                Some(Path::new("dangling-target.out")),
                &root,
            )
            .expect_err("dangling symlink pointing at the other report path must be rejected");
            assert!(
                dangling.to_string().contains("resolve to the same file"),
                "{dangling}"
            );

            let orig = root.join("hard-a.out");
            let hard = root.join("hard-b.out");
            std::fs::write(&orig, "existing").unwrap();
            std::fs::hard_link(&orig, &hard).unwrap();
            let hardlinked = check_distinct_report_outputs(
                Some(Path::new("hard-a.out")),
                Some(Path::new("hard-b.out")),
                &root,
            )
            .expect_err("hard-linked existing outputs must be rejected");
            assert!(
                hardlinked.to_string().contains("resolve to the same file"),
                "{hardlinked}"
            );

            let hardlinked_via_missing_parent = check_distinct_report_outputs(
                Some(Path::new("missing/../hard-a.out")),
                Some(Path::new("hard-b.out")),
                &root,
            )
            .expect_err("nonexistent parent/.. must be rejected");
            assert!(
                hardlinked_via_missing_parent
                    .to_string()
                    .contains("cannot traverse parent directory"),
                "{hardlinked_via_missing_parent}"
            );

            let trailing_dot = check_distinct_report_outputs(
                Some(Path::new("hard-a.out/.")),
                Some(Path::new("report.json")),
                &root,
            )
            .expect_err("trailing /. must be rejected");
            assert!(
                trailing_dot.to_string().contains("not a directory"),
                "{trailing_dot}"
            );

            std::os::unix::fs::symlink(Path::new("cycle/../cycle"), root.join("cycle")).unwrap();
            let cycle_err = check_distinct_report_outputs(
                Some(Path::new("cycle")),
                Some(Path::new("report.json")),
                &root,
            )
            .expect_err("branching symlink loop must fail fast with a bounded expansion budget");
            assert!(
                format!("{cycle_err:#}")
                    .to_lowercase()
                    .contains("too many levels of symbolic links"),
                "{cycle_err:#}"
            );

            // Symlink whose target ends with `/.` pointing at a regular file must fail without
            // overwriting the file.
            let precious = root.join("precious.txt");
            std::fs::write(&precious, "keep me").unwrap();
            std::os::unix::fs::symlink(Path::new("precious.txt/."), root.join("dot-link.md"))
                .unwrap();
            let dot_link_err = super::write_report_files(
                &[(root.join("dot-link.md").as_path(), "--markdown-output", "x")],
                &root,
            )
            .expect_err("symlink targeting file/. must be rejected");
            assert!(
                !dot_link_err.to_string().is_empty(),
                "expected traversal error: {dot_link_err:#}"
            );
            assert_eq!(std::fs::read_to_string(&precious).unwrap(), "keep me");

            // Dangling symlink whose target ends with `/.` must also be rejected.
            std::os::unix::fs::symlink(Path::new("not-there/."), root.join("dangling-dot.md"))
                .unwrap();
            let dangling_dot_err = check_distinct_report_outputs(
                Some(Path::new("dangling-dot.md")),
                Some(Path::new("report.json")),
                &root,
            )
            .expect_err("dangling symlink targeting missing/. must be rejected");
            assert!(
                dangling_dot_err
                    .to_string()
                    .contains("must name a file, not a directory"),
                "{dangling_dot_err:#}"
            );

            // Traversing through a chmod-000 directory with `..` must fail with EACCES and must
            // never overwrite an existing file.
            {
                use std::os::unix::fs::PermissionsExt;
                let locked = root.join("locked");
                std::fs::create_dir_all(&locked).unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
                let locked_err = super::write_report_files(
                    &[(
                        Path::new("locked/../precious.txt"),
                        "--markdown-output",
                        "overwrite",
                    )],
                    &root,
                );
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
                assert!(
                    locked_err.is_err(),
                    "traversing chmod-000 dir via .. must fail"
                );
                assert_eq!(std::fs::read_to_string(&precious).unwrap(), "keep me");
            }

            // A 41-link symlink chain exceeds kernel MAXSYMLINKS (40) and must fail with ELOOP
            // rather than resolving through textual expansion.
            let chain_dir = root.join("chain");
            std::fs::create_dir_all(&chain_dir).unwrap();
            std::fs::write(chain_dir.join("target.md"), "untouched").unwrap();
            std::os::unix::fs::symlink(Path::new("target.md"), chain_dir.join("l40")).unwrap();
            for i in (0..40).rev() {
                std::os::unix::fs::symlink(
                    Path::new(&format!("l{}", i + 1)),
                    chain_dir.join(format!("l{i}")),
                )
                .unwrap();
            }
            let chain_err = super::write_report_files(
                &[(chain_dir.join("l0").as_path(), "--markdown-output", "boom")],
                &root,
            )
            .expect_err("41-link chain must be rejected");
            assert!(
                format!("{chain_err:#}")
                    .to_lowercase()
                    .contains("too many levels of symbolic links"),
                "{chain_err:#}"
            );
            assert_eq!(
                std::fs::read_to_string(chain_dir.join("target.md")).unwrap(),
                "untouched"
            );
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn write_report_files_stages_atomically_and_preserves_existing_on_failure() {
        // Canonicalize the root so `PublishOps` hook path checks match canonicalized report
        // destinations even when `TMPDIR` traverses a symlink (e.g. `/var` -> `/private/var`).
        let root = std::fs::canonicalize(temp_root("changes-output-atomic")).unwrap();
        std::fs::create_dir_all(&root).unwrap();

        // 1. Directory sibling fails before modifying pre-existing report.
        let existing_md = root.join("existing.md");
        std::fs::write(&existing_md, "previous markdown").unwrap();
        let dir_as_json = root.join("json-dir");
        std::fs::create_dir_all(&dir_as_json).unwrap();
        let stage_err = super::write_report_files(
            &[
                (existing_md.as_path(), "--markdown-output", "new markdown"),
                (dir_as_json.as_path(), "--json-output", "{}"),
            ],
            &root,
        )
        .expect_err("directory destination must fail before publishing sibling report");
        assert!(
            stage_err.to_string().contains("is a directory"),
            "{stage_err}"
        );
        assert_eq!(
            std::fs::read_to_string(&existing_md).unwrap(),
            "previous markdown"
        );

        // 2. Overlong filename (ENAMETOOLONG) fails during destination inspection before touching
        //    the sibling report.
        let overlong = root.join("z".repeat(256));
        let overlong_err = super::write_report_files(
            &[
                (existing_md.as_path(), "--markdown-output", "new markdown"),
                (overlong.as_path(), "--json-output", "{}"),
            ],
            &root,
        )
        .expect_err("overlong filename must fail before modifying prior report");
        assert!(
            overlong_err.to_string().contains("failed to inspect"),
            "{overlong_err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&existing_md).unwrap(),
            "previous markdown"
        );

        // 2b. PublishedBackup rollback restores atomically-swapped files, restores originals even
        //     if a third party deleted the published file, removes newly published ones via private
        //     quarantine, and retains backups with recovery notes on double-fault I/O errors.
        {
            let test_published_identity = |path: &std::path::Path, contents: &str| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let file = std::fs::File::open(path).unwrap();
                    let meta = file.metadata().unwrap();
                    Some(super::PublishedIdentity::Unix {
                        file,
                        dev: meta.dev(),
                        ino: meta.ino(),
                        bytes: contents.as_bytes().to_vec(),
                    })
                }
                #[cfg(not(unix))]
                {
                    let _ = contents;
                    Some(super::PublishedIdentity::Snapshot(
                        super::capture_backup_identity(
                            path,
                            &std::fs::symlink_metadata(path).unwrap(),
                        ),
                    ))
                }
            };
            let mut noreplace = super::rename_noreplace_path;
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            let mut exchange = super::rename_exchange_path;
            let mut apply_perms = super::apply_staged_permissions;
            let mut ops = super::PublishOps {
                noreplace: &mut noreplace,
                #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                exchange: &mut exchange,
                apply_permissions: &mut apply_perms,
            };
            let test_parked_backup = |path: &std::path::Path| super::ParkedBackup {
                path: path.to_path_buf(),
                #[cfg(unix)]
                identity: super::any_inode_identity(path).unwrap(),
                #[cfg(not(unix))]
                identity: super::capture_backup_identity(
                    path,
                    &std::fs::symlink_metadata(path).unwrap(),
                ),
            };
            let bak = root.join("rollback-unit.bak");
            std::fs::write(&bak, "previous markdown").unwrap();
            let replacement = root.join("replacement.tmp");
            std::fs::write(&replacement, "overwritten").unwrap();
            let replacement_id = test_published_identity(&replacement, "overwritten");
            std::fs::rename(&replacement, &existing_md).unwrap();
            let guard = super::PublishedBackup {
                label: "--markdown-output".to_string(),
                backup_description: "original",
                final_path: existing_md.clone(),
                backup: Some(test_parked_backup(&bak)),
                published_identity: replacement_id,
            };
            assert!(guard.rollback(&[], &mut ops).is_none());
            assert_eq!(
                std::fs::read_to_string(&existing_md).unwrap(),
                "previous markdown"
            );
            assert!(!bak.exists());

            // Deleted published file still restores the parked original cleanly.
            let deleted_target = root.join("deleted-before-rollback.md");
            let deleted_bak = root.join("deleted-before-rollback.bak");
            std::fs::write(&deleted_bak, "original-before-delete").unwrap();
            let del_guard = super::PublishedBackup {
                label: "--markdown-output".to_string(),
                backup_description: "original",
                final_path: deleted_target.clone(),
                backup: Some(test_parked_backup(&deleted_bak)),
                published_identity: None,
            };
            assert!(del_guard.rollback(&[], &mut ops).is_none());
            assert_eq!(
                std::fs::read_to_string(&deleted_target).unwrap(),
                "original-before-delete"
            );
            assert!(!deleted_bak.exists());
            let _ = std::fs::remove_file(&deleted_target);

            // Newly published file rolls back via private quarantine.
            let fresh = root.join("newly-published.md");
            std::fs::write(&fresh, "transient").unwrap();
            let fresh_id = test_published_identity(&fresh, "transient");
            let fresh_guard = super::PublishedBackup {
                label: "--markdown-output".to_string(),
                backup_description: "original",
                final_path: fresh.clone(),
                backup: None,
                published_identity: fresh_id,
            };
            assert!(fresh_guard.rollback(&[], &mut ops).is_none());
            assert!(!fresh.exists());

            // Double-fault I/O error during rollback retains the backup and returns its path.
            let eio_target = root.join("eio-target.md");
            let eio_bak = root.join("eio-target.bak");
            std::fs::write(&eio_target, "published").unwrap();
            std::fs::write(&eio_bak, "precious-original").unwrap();
            let mut fail_noreplace = |_: &std::path::Path, _: &std::path::Path| {
                Err(std::io::Error::other("injected EIO"))
            };
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            let mut fail_exchange = |_: &std::path::Path, _: &std::path::Path| {
                Err(std::io::Error::other("injected EIO"))
            };
            let mut fail_perms = super::apply_staged_permissions;
            let mut fail_ops = super::PublishOps {
                noreplace: &mut fail_noreplace,
                #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                exchange: &mut fail_exchange,
                apply_permissions: &mut fail_perms,
            };
            let eio_guard = super::PublishedBackup {
                label: "--markdown-output".to_string(),
                backup_description: "original",
                final_path: eio_target.clone(),
                backup: Some(test_parked_backup(&eio_bak)),
                published_identity: test_published_identity(&eio_target, "published"),
            };
            let note = eio_guard
                .rollback(&[], &mut fail_ops)
                .expect("failed rollback must report preserved backup path");
            assert!(note.contains(&eio_bak.display().to_string()), "{note}");
            assert_eq!(
                std::fs::read_to_string(&eio_bak).unwrap(),
                "precious-original"
            );
            let _ = std::fs::remove_file(&eio_target);
            let _ = std::fs::remove_file(&eio_bak);
        }

        // 3. Failing special device (/dev/full) runs before renaming regular siblings.
        #[cfg(target_os = "linux")]
        if std::path::Path::new("/dev/full").exists() {
            let dev_full = std::path::Path::new("/dev/full");
            let full_err = super::write_report_files(
                &[
                    (existing_md.as_path(), "--markdown-output", "new markdown"),
                    (dev_full, "--json-output", "{}"),
                ],
                &root,
            )
            .expect_err("/dev/full must fail before touching sibling regular report");
            assert!(
                full_err.to_string().contains("failed to write"),
                "{full_err}"
            );
            assert_eq!(
                std::fs::read_to_string(&existing_md).unwrap(),
                "previous markdown"
            );
        }

        // 4. Permissions preserved (0600, symlink -> 0640) and read-only (0444) refused.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let private_md = root.join("private.md");
            std::fs::write(&private_md, "old").unwrap();
            std::fs::set_permissions(&private_md, std::fs::Permissions::from_mode(0o600)).unwrap();
            super::write_report_files(
                &[(private_md.as_path(), "--markdown-output", "updated")],
                &root,
            )
            .expect("0600 file updates cleanly");
            assert_eq!(std::fs::read_to_string(&private_md).unwrap(), "updated");
            assert_eq!(
                std::fs::metadata(&private_md).unwrap().permissions().mode() & 0o777,
                0o600
            );

            let target_640 = root.join("target-640.md");
            let link_640 = root.join("link-640.md");
            std::fs::write(&target_640, "old-link").unwrap();
            std::fs::set_permissions(&target_640, std::fs::Permissions::from_mode(0o640)).unwrap();
            std::os::unix::fs::symlink(&target_640, &link_640).unwrap();
            super::write_report_files(
                &[(link_640.as_path(), "--markdown-output", "new-link")],
                &root,
            )
            .expect("symlinked 0640 file updates cleanly");
            assert!(std::fs::symlink_metadata(&link_640)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&target_640).unwrap(), "new-link");
            assert_eq!(
                std::fs::metadata(&target_640).unwrap().permissions().mode() & 0o777,
                0o640
            );

            let readonly_md = root.join("readonly.md");
            std::fs::write(&readonly_md, "immutable").unwrap();
            std::fs::set_permissions(&readonly_md, std::fs::Permissions::from_mode(0o444)).unwrap();
            let ro_err = super::write_report_files(
                &[(readonly_md.as_path(), "--markdown-output", "overwrite")],
                &root,
            )
            .expect_err("0444 read-only file must be refused");
            assert!(ro_err.to_string().contains("failed to open"), "{ro_err}");
            assert_eq!(std::fs::read_to_string(&readonly_md).unwrap(), "immutable");
            std::fs::set_permissions(&readonly_md, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        // 5. Pipe-backed, regular-file-backed, and unlinked-file-backed /proc/self/fd/N
        // destinations write directly without temp-file replacement, preserving prior bytes & inode.
        #[cfg(target_os = "linux")]
        {
            use std::io::{Read, Seek, SeekFrom};
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            use std::process::{Command, Stdio};
            let mut child = Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn cat for pipe test");
            let stdin = child.stdin.take().expect("piped stdin");
            let pipe_path = PathBuf::from(format!("/proc/self/fd/{}", stdin.as_raw_fd()));
            super::write_report_files(
                &[(pipe_path.as_path(), "--markdown-output", "via pipe\n")],
                &root,
            )
            .expect("pipe-backed destination must succeed");
            drop(stdin);
            let output = child.wait_with_output().expect("wait for cat");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"via pipe\n");

            // Regular-file-backed fd alias must append to the existing inode, never replace it.
            let backed_log = root.join("backed.log");
            std::fs::write(&backed_log, "prior line\n").unwrap();
            let prior_ino = std::fs::metadata(&backed_log).unwrap().ino();
            let log_fd = std::fs::OpenOptions::new()
                .append(true)
                .open(&backed_log)
                .unwrap();
            let fd_alias = PathBuf::from(format!("/proc/self/fd/{}", log_fd.as_raw_fd()));
            // Also verify detection through a custom symlink pointing at the fd alias.
            let custom_fd_link = root.join("custom-fd-link");
            std::os::unix::fs::symlink(&fd_alias, &custom_fd_link).unwrap();
            super::write_report_files(
                &[(custom_fd_link.as_path(), "--markdown-output", "md body\n")],
                &root,
            )
            .expect("regular-file-backed fd alias must append cleanly");
            drop(log_fd);
            assert_eq!(std::fs::metadata(&backed_log).unwrap().ino(), prior_ino);
            assert_eq!(
                std::fs::read_to_string(&backed_log).unwrap(),
                "prior line\nmd body\n"
            );

            // Unlinked temp-file-backed fd alias must write to the open inode without creating a
            // stray `#... (deleted)` file in the directory.
            let unlinked_dir = root.join("unlinked-check");
            std::fs::create_dir_all(&unlinked_dir).unwrap();
            let unlinked_path = unlinked_dir.join("ephemeral.log");
            let mut unlinked_fd = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&unlinked_path)
                .unwrap();
            std::fs::remove_file(&unlinked_path).unwrap();
            let unlinked_alias =
                PathBuf::from(format!("/proc/self/fd/{}", unlinked_fd.as_raw_fd()));
            super::write_report_files(
                &[(
                    unlinked_alias.as_path(),
                    "--markdown-output",
                    "unlinked body\n",
                )],
                &unlinked_dir,
            )
            .expect("unlinked regular-file fd alias must write cleanly");
            unlinked_fd.seek(SeekFrom::Start(0)).unwrap();
            let mut read_back = String::new();
            unlinked_fd.read_to_string(&mut read_back).unwrap();
            assert_eq!(read_back, "unlinked body\n");
            assert_eq!(
                std::fs::read_dir(&unlinked_dir).unwrap().count(),
                0,
                "unlinked fd write must not create any stray `(deleted)` file"
            );
            // Read-only fd alias (`O_RDONLY`) must fail before writing or replacing any sibling.
            let ro_log = root.join("ro-fd.log");
            let ro_sibling = root.join("ro-sibling.json");
            std::fs::write(&ro_log, "prior-ro\n").unwrap();
            std::fs::write(&ro_sibling, "keep-sibling").unwrap();
            let ro_fd = std::fs::File::open(&ro_log).unwrap();
            let ro_alias = PathBuf::from(format!("/proc/self/fd/{}", ro_fd.as_raw_fd()));
            let ro_fd_err = super::write_report_files(
                &[
                    (ro_alias.as_path(), "--markdown-output", "must-not-write"),
                    (ro_sibling.as_path(), "--json-output", "{}"),
                ],
                &root,
            )
            .expect_err("read-only fd alias must fail without touching sibling");
            assert!(
                ro_fd_err.to_string().contains("not open for writing"),
                "{ro_fd_err:#}"
            );
            drop(ro_fd);
            assert_eq!(std::fs::read_to_string(&ro_log).unwrap(), "prior-ro\n");
            assert_eq!(
                std::fs::read_to_string(&ro_sibling).unwrap(),
                "keep-sibling"
            );

            // Non-mutating stdio-conflict check must reject any non-stdout/stderr destination
            // (regular file or secondary fd alias) resolving to the same regular file as stdout or
            // stderr, while permitting explicit `DirectStream::{Stdout,Stderr}` and non-regular
            // pipe destinations.
            {
                let dual_path = root.join("dual-stdio-conflict.log");
                std::fs::write(&dual_path, "prior\n").unwrap();
                let dual_meta = std::fs::metadata(&dual_path).unwrap();
                let regular_dest = super::ResolvedDestination::Regular(dual_path.clone());

                let out_err = super::check_distinct_from_stdio_with(
                    dual_path.as_path(),
                    "--markdown-output",
                    &regular_dest,
                    Some(&dual_meta),
                    None,
                )
                .expect_err("regular file matching stdout must be rejected");
                assert!(
                    out_err.to_string().contains("same regular file as stdout"),
                    "{out_err:#}"
                );

                let err_err = super::check_distinct_from_stdio_with(
                    dual_path.as_path(),
                    "--json-output",
                    &regular_dest,
                    None,
                    Some(&dual_meta),
                )
                .expect_err("regular file matching stderr must be rejected");
                assert!(
                    err_err.to_string().contains("same regular file as stderr"),
                    "{err_err:#}"
                );

                // Regular-file destination matching BOTH stdout and stderr (`--markdown-output log
                // >log 2>&1`) must emit the dedicated non-circular message with no `/dev/` hint.
                let both_err = super::check_distinct_from_stdio_with(
                    dual_path.as_path(),
                    "--markdown-output",
                    &regular_dest,
                    Some(&dual_meta),
                    Some(&dual_meta),
                )
                .expect_err("regular file matching both stdout and stderr must be rejected");
                let both_msg = both_err.to_string();
                assert!(
                    both_msg
                        .contains("resolves to the same regular file as both stdout and stderr")
                        && !both_msg.contains("use /dev/"),
                    "{both_err:#}"
                );

                let fd_file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&dual_path)
                    .unwrap();
                let fd_alias_path = PathBuf::from(format!("/proc/self/fd/{}", fd_file.as_raw_fd()));
                let fd_dest = super::ResolvedDestination::Direct {
                    path: fd_alias_path.clone(),
                    stream: super::DirectStream::FdAliasAppend {
                        expected_identity: (dual_meta.dev(), dual_meta.ino()),
                        is_regular_file: true,
                    },
                };
                let fd_out_err = super::check_distinct_from_stdio_with(
                    fd_alias_path.as_path(),
                    "--markdown-output",
                    &fd_dest,
                    Some(&dual_meta),
                    None,
                )
                .expect_err("non-stdout fd alias targeting stdout's regular file must be rejected");
                assert!(
                    fd_out_err
                        .to_string()
                        .contains("same regular file as stdout"),
                    "{fd_out_err:#}"
                );
                let fd_err_err = super::check_distinct_from_stdio_with(
                    fd_alias_path.as_path(),
                    "--json-output",
                    &fd_dest,
                    None,
                    Some(&dual_meta),
                )
                .expect_err("non-stderr fd alias targeting stderr's regular file must be rejected");
                assert!(
                    fd_err_err
                        .to_string()
                        .contains("same regular file as stderr"),
                    "{fd_err_err:#}"
                );
                drop(fd_file);

                // Point `path` directly at `dual_path` so these assertions non-vacuously pin each
                // stream's self-exemption while rejecting cross-stream collisions (`>out 2>out`
                // with `--markdown-output /dev/stderr` or `/dev/stdout`).
                let explicit_stdout = super::ResolvedDestination::Direct {
                    path: dual_path.clone(),
                    stream: super::DirectStream::Stdout,
                };
                super::check_distinct_from_stdio_with(
                    std::path::Path::new("/dev/stdout"),
                    "--markdown-output",
                    &explicit_stdout,
                    Some(&dual_meta),
                    None,
                )
                .expect("explicit /dev/stdout must remain allowed when stderr is distinct");
                let stdout_vs_stderr = super::check_distinct_from_stdio_with(
                    std::path::Path::new("/dev/stdout"),
                    "--markdown-output",
                    &explicit_stdout,
                    Some(&dual_meta),
                    Some(&dual_meta),
                )
                .expect_err(
                    "/dev/stdout must fail closed when stderr targets the same regular file",
                );
                let stdout_msg = stdout_vs_stderr.to_string();
                assert!(
                    stdout_msg
                        .contains("resolves to the same regular file as both stdout and stderr")
                        && !stdout_msg.contains("use /dev/"),
                    "{stdout_vs_stderr:#}"
                );

                let explicit_stderr = super::ResolvedDestination::Direct {
                    path: dual_path,
                    stream: super::DirectStream::Stderr,
                };
                super::check_distinct_from_stdio_with(
                    std::path::Path::new("/dev/stderr"),
                    "--markdown-output",
                    &explicit_stderr,
                    None,
                    Some(&dual_meta),
                )
                .expect("explicit /dev/stderr must remain allowed when stdout is distinct");
                let stderr_vs_stdout = super::check_distinct_from_stdio_with(
                    std::path::Path::new("/dev/stderr"),
                    "--markdown-output",
                    &explicit_stderr,
                    Some(&dual_meta),
                    Some(&dual_meta),
                )
                .expect_err(
                    "/dev/stderr must fail closed when stdout targets the same regular file",
                );
                let stderr_msg = stderr_vs_stdout.to_string();
                assert!(
                    stderr_msg
                        .contains("resolves to the same regular file as both stdout and stderr")
                        && !stderr_msg.contains("use /dev/"),
                    "{stderr_vs_stdout:#}"
                );

                // Non-regular pipes (`!is_file()`) must remain allowed even with matching `(dev, ino)`.
                let mut pipe_child = Command::new("cat")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("spawn cat for pipe metadata test");
                let pipe_in = pipe_child.stdin.take().expect("piped stdin");
                let pipe_fd_path = PathBuf::from(format!("/proc/self/fd/{}", pipe_in.as_raw_fd()));
                let pipe_meta = std::fs::metadata(&pipe_fd_path).unwrap();
                let pipe_dest = super::ResolvedDestination::Direct {
                    path: pipe_fd_path.clone(),
                    stream: super::DirectStream::FdAliasAppend {
                        expected_identity: (pipe_meta.dev(), pipe_meta.ino()),
                        is_regular_file: false,
                    },
                };
                super::check_distinct_from_stdio_with(
                    pipe_fd_path.as_path(),
                    "--markdown-output",
                    &pipe_dest,
                    Some(&pipe_meta),
                    Some(&pipe_meta),
                )
                .expect("pipe-backed secondary fd matching pipe stdio must remain allowed");
                drop(pipe_in);
                let _ = pipe_child.wait();
            }

            // `classify_fd_alias` recognizes foreign PIDs, `/task/<tid>/`, and embedded `/./`.
            let self_pid = std::process::id();
            let other_pid = self_pid.saturating_add(1);
            assert_eq!(
                super::classify_fd_alias(std::path::Path::new("/proc/thread-self/fd/./2")),
                Some(super::FdAlias::OwnFd(2))
            );
            assert_eq!(
                super::classify_fd_alias(std::path::Path::new("/proc/self/task/1234/fd/2")),
                Some(super::FdAlias::OwnFd(2))
            );
            assert_eq!(
                super::classify_fd_alias(&PathBuf::from(format!("/proc/{other_pid}/fd/3"))),
                Some(super::FdAlias::ForeignFd {
                    pid: other_pid,
                    fd: 3,
                })
            );
            assert_eq!(
                super::classify_fd_alias(&PathBuf::from(format!(
                    "/proc/{other_pid}/task/99/fd/./4"
                ))),
                Some(super::FdAlias::ForeignFd {
                    pid: other_pid,
                    fd: 4,
                })
            );
        }

        // 5b. End-to-end rename-failure rollback inside `publish_staged_reports_with` restores the
        // first existing report and cleans up uncommitted temp & backup files.
        {
            let rb_dir = root.join("publish-rollback-loop");
            std::fs::create_dir_all(&rb_dir).unwrap();
            let first = rb_dir.join("first.md");
            let second = rb_dir.join("second.json");
            std::fs::write(&first, "original-first").unwrap();
            let first_dest =
                super::resolve_report_destination(&first, "--markdown-output", &rb_dir).unwrap();
            let second_dest =
                super::resolve_report_destination(&second, "--json-output", &rb_dir).unwrap();
            let forbidden = vec![
                first_dest.path().to_path_buf(),
                second_dest.path().to_path_buf(),
            ];
            let mut staged = vec![
                super::stage_one_report(
                    first.as_path(),
                    "--markdown-output",
                    "updated-first",
                    first_dest,
                    &forbidden,
                )
                .unwrap(),
                super::stage_one_report(
                    second.as_path(),
                    "--json-output",
                    "{\"ok\":true}",
                    second_dest,
                    &forbidden,
                )
                .unwrap(),
            ];
            let mut fail_second = |from: &std::path::Path, to: &std::path::Path| {
                if to == second.as_path() {
                    Err(std::io::Error::other("injected second publish failure"))
                } else {
                    super::rename_noreplace_path(from, to)
                }
            };
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            let mut real_exchange = super::rename_exchange_path;
            let mut apply_perms = super::apply_staged_permissions;
            let mut ops = super::PublishOps {
                noreplace: &mut fail_second,
                #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                exchange: &mut real_exchange,
                apply_permissions: &mut apply_perms,
            };
            let err = super::publish_staged_reports_with(&mut staged, &forbidden, &mut ops)
                .expect_err("second publish failure must roll back first report");
            assert!(err.to_string().contains("failed to publish"), "{err:#}");
            drop(staged);
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "original-first");
            assert!(!second.exists());
            assert_eq!(
                std::fs::read_dir(&rb_dir).unwrap().count(),
                1,
                "only original first.md may remain after rollback"
            );

            // Concurrently created `0444` file at an initially-absent second destination must fail
            // no-clobber publication without overwriting it and must roll back the first report.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let first_dest =
                    super::resolve_report_destination(&first, "--markdown-output", &rb_dir)
                        .unwrap();
                let second_dest =
                    super::resolve_report_destination(&second, "--json-output", &rb_dir).unwrap();
                let mut staged = vec![
                    super::stage_one_report(
                        first.as_path(),
                        "--markdown-output",
                        "updated-first",
                        first_dest,
                        &forbidden,
                    )
                    .unwrap(),
                    super::stage_one_report(
                        second.as_path(),
                        "--json-output",
                        "{\"ok\":true}",
                        second_dest,
                        &forbidden,
                    )
                    .unwrap(),
                ];
                // Simulate a concurrent writer creating a read-only file between staging and publish.
                std::fs::write(&second, "concurrent-ro").unwrap();
                std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o444)).unwrap();
                let mut real_noreplace = super::rename_noreplace_path;
                #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                let mut real_exchange = super::rename_exchange_path;
                let mut apply_perms = super::apply_staged_permissions;
                let mut ops = super::PublishOps {
                    noreplace: &mut real_noreplace,
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    exchange: &mut real_exchange,
                    apply_permissions: &mut apply_perms,
                };
                let clash_err =
                    super::publish_staged_reports_with(&mut staged, &forbidden, &mut ops)
                        .expect_err(
                            "concurrently created destination must fail no-clobber publish",
                        );
                assert!(
                    clash_err
                        .to_string()
                        .contains("appeared concurrently before publication"),
                    "{clash_err:#}"
                );
                drop(staged);
                assert_eq!(std::fs::read_to_string(&first).unwrap(), "original-first");
                assert_eq!(std::fs::read_to_string(&second).unwrap(), "concurrent-ro");
                std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o600)).unwrap();

                // Existing destination that becomes `0444` (same inode) OR is replaced by a new
                // `0444` file (different inode) either before pre-validation OR in the race window
                // right at `ops.exchange` must fail validation, preserve the `0444` file, and roll
                // back earlier siblings.
                for (replace_inode, inject_at_exchange) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    std::fs::write(&first, "original-first").unwrap();
                    std::fs::write(&second, "original-second").unwrap();
                    let first_dest =
                        super::resolve_report_destination(&first, "--markdown-output", &rb_dir)
                            .unwrap();
                    let second_dest =
                        super::resolve_report_destination(&second, "--json-output", &rb_dir)
                            .unwrap();
                    let mut staged = vec![
                        super::stage_one_report(
                            first.as_path(),
                            "--markdown-output",
                            "updated-first",
                            first_dest,
                            &forbidden,
                        )
                        .unwrap(),
                        super::stage_one_report(
                            second.as_path(),
                            "--json-output",
                            "{\"ok\":true}",
                            second_dest,
                            &forbidden,
                        )
                        .unwrap(),
                    ];
                    let mutate_second = || {
                        if replace_inode {
                            let repl = rb_dir.join("replacement-ro.json");
                            std::fs::write(&repl, "replaced-ro").unwrap();
                            std::fs::set_permissions(&repl, std::fs::Permissions::from_mode(0o444))
                                .unwrap();
                            std::fs::rename(&repl, &second).unwrap();
                        } else {
                            std::fs::set_permissions(
                                &second,
                                std::fs::Permissions::from_mode(0o444),
                            )
                            .unwrap();
                        }
                    };
                    if !inject_at_exchange {
                        mutate_second();
                    }
                    let mut mutated = false;
                    let mut hooked_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
                        if inject_at_exchange && from == second.as_path() && !mutated {
                            mutated = true;
                            mutate_second();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut hooked_exchange = |left: &std::path::Path, right: &std::path::Path| {
                        if inject_at_exchange && right == second.as_path() && !mutated {
                            mutated = true;
                            mutate_second();
                        }
                        super::rename_exchange_path(left, right)
                    };
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hooked_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut hooked_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let reval_err =
                        super::publish_staged_reports_with(&mut staged, &forbidden, &mut ops)
                            .expect_err("mutated/chmod-0444 existing target must fail validation");
                    drop(staged);
                    assert_eq!(
                        std::fs::read_to_string(&first).unwrap(),
                        "original-first",
                        "prior sibling must roll back ({reval_err:#})"
                    );
                    if replace_inode && inject_at_exchange {
                        // A different-inode replacement inside `exchange` cannot be distinguished
                        // from a post-exchange backup replacement on POSIX; fail closed, preserve
                        // the `0444` file on disk, and surface its path in the recovery note.
                        assert!(
                            format!("{reval_err:#}").contains("unverified file at")
                                && format!("{reval_err:#}").contains("was preserved"),
                            "unverified swapped file must be preserved & reported: {reval_err:#}"
                        );
                        let mut preserved_ro = None;
                        for entry in std::fs::read_dir(&rb_dir).unwrap() {
                            let path = entry.unwrap().path();
                            if path != first
                                && path != second
                                && std::fs::read_to_string(&path).ok().as_deref()
                                    == Some("replaced-ro")
                            {
                                preserved_ro = Some(path);
                            }
                        }
                        let preserved_ro =
                            preserved_ro.expect("0444 replacement must survive intact on disk");
                        std::fs::set_permissions(
                            &preserved_ro,
                            std::fs::Permissions::from_mode(0o600),
                        )
                        .unwrap();
                        let _ = std::fs::remove_file(&preserved_ro);
                    } else {
                        let expected_second = if replace_inode {
                            "replaced-ro"
                        } else {
                            "original-second"
                        };
                        assert_eq!(
                            std::fs::read_to_string(&second).unwrap(),
                            expected_second,
                            "concurrently protected target must remain untouched ({reval_err:#})"
                        );
                    }
                    std::fs::set_permissions(&second, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                }

                // Rollback must also detect an in-place edit (same dev/ino, modified bytes) to the
                // first published file before the second publish fails, preserving the concurrent
                // in-place edit and retaining the original backup with a recovery note.
                {
                    let rb_inplace = root.join("rollback-inplace");
                    std::fs::create_dir_all(&rb_inplace).unwrap();
                    let r1 = rb_inplace.join("first.md");
                    let r2 = rb_inplace.join("second.json");
                    std::fs::write(&r1, "old-r1").unwrap();
                    let d1 =
                        super::resolve_report_destination(&r1, "--markdown-output", &rb_inplace)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&r2, "--json-output", &rb_inplace)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "new-r1",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut edited_r1 = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !edited_r1 {
                            edited_r1 = true;
                            // Overwrite the exact same inode in place (O_WRONLY | O_TRUNC).
                            std::fs::write(&r1, "in-place-edit").unwrap();
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let rb_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    assert_eq!(
                        std::fs::read_to_string(&r1).unwrap(),
                        "in-place-edit",
                        "rollback must preserve concurrent in-place edits ({rb_err:#})"
                    );
                    assert!(
                        format!("{rb_err:#}").contains("original --markdown-output preserved"),
                        "retained backup path must be surfaced: {rb_err:#}"
                    );
                }

                // Rollback must never overwrite or delete a newer concurrent `0444` file that
                // replaced the first report before a failing second publish triggered rollback.
                // When the first report previously existed, the original is retained and reported.
                for first_existed in [true, false] {
                    let rb_conc = root.join(format!("rollback-concurrent-{first_existed}"));
                    std::fs::create_dir_all(&rb_conc).unwrap();
                    let r1 = rb_conc.join("first.md");
                    let r2 = rb_conc.join("second.json");
                    if first_existed {
                        std::fs::write(&r1, "old-r1").unwrap();
                    }
                    let d1 = super::resolve_report_destination(&r1, "--markdown-output", &rb_conc)
                        .unwrap();
                    let d2 =
                        super::resolve_report_destination(&r2, "--json-output", &rb_conc).unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "new-r1",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut swapped_r1 = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !swapped_r1 {
                            swapped_r1 = true;
                            let newer = rb_conc.join("newer-ro.md");
                            std::fs::write(&newer, "concurrent-newer-0444").unwrap();
                            std::fs::set_permissions(
                                &newer,
                                std::fs::Permissions::from_mode(0o444),
                            )
                            .unwrap();
                            std::fs::rename(&newer, &r1).unwrap();
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let rb_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    assert_eq!(
                        std::fs::read_to_string(&r1).unwrap(),
                        "concurrent-newer-0444",
                        "rollback must never clobber or delete a concurrent replacement ({rb_err:#})"
                    );
                    std::fs::set_permissions(&r1, std::fs::Permissions::from_mode(0o600)).unwrap();
                    if first_existed {
                        assert!(
                            format!("{rb_err:#}").contains("original --markdown-output preserved"),
                            "retained backup path must be surfaced: {rb_err:#}"
                        );
                    } else {
                        assert_eq!(
                            std::fs::read_dir(&rb_conc).unwrap().count(),
                            1,
                            "no stray undo/temp files may remain when first report was new"
                        );
                    }
                }

                // Unsupported filesystem rename flags (`EINVAL`) surface an actionable message.
                let einval = std::io::Error::from_raw_os_error(22);
                assert!(
                    super::format_publish_error_detail(&einval, true)
                        .contains("atomic no-replace/exchange renames"),
                    "EINVAL must produce an actionable filesystem message"
                );

                // Write-only (`0200`) existing first destination with a second output must succeed
                // without needing read permission for the rollback backup.
                let wo_dir = root.join("write-only-pair");
                std::fs::create_dir_all(&wo_dir).unwrap();
                let wo_md = wo_dir.join("wo.md");
                let wo_js = wo_dir.join("wo.json");
                std::fs::write(&wo_md, "old-wo").unwrap();
                std::fs::set_permissions(&wo_md, std::fs::Permissions::from_mode(0o200)).unwrap();
                super::write_report_files(
                    &[
                        (wo_md.as_path(), "--markdown-output", "new-wo-md"),
                        (wo_js.as_path(), "--json-output", "new-wo-js"),
                    ],
                    &wo_dir,
                )
                .expect("write-only 0200 existing first destination must publish cleanly");
                assert_eq!(
                    std::fs::metadata(&wo_md).unwrap().permissions().mode() & 0o777,
                    0o200
                );
                std::fs::set_permissions(&wo_md, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(std::fs::read_to_string(&wo_md).unwrap(), "new-wo-md");
                assert_eq!(std::fs::read_to_string(&wo_js).unwrap(), "new-wo-js");

                // Write-only (`0200`) concurrent equal-length in-place edit (even with unchanged
                // mtime) must still be detected during rollback via our pinned readable handle.
                {
                    let wo_rb_dir = root.join("write-only-inplace-rollback");
                    std::fs::create_dir_all(&wo_rb_dir).unwrap();
                    let w1 = wo_rb_dir.join("first.md");
                    let w2 = wo_rb_dir.join("second.json");
                    std::fs::write(&w1, "old-0200").unwrap();
                    std::fs::set_permissions(&w1, std::fs::Permissions::from_mode(0o200)).unwrap();
                    let d1 =
                        super::resolve_report_destination(&w1, "--markdown-output", &wo_rb_dir)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&w2, "--json-output", &wo_rb_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            w1.as_path(),
                            "--markdown-output",
                            "new-0200",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(w2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut edited_w1 = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == w2.as_path() && !edited_w1 {
                            edited_w1 = true;
                            let prior_mtime = std::fs::metadata(&w1).unwrap().modified().unwrap();
                            // Overwrite the exact same 0200 inode with equal-length bytes and
                            // restore its original mtime.
                            let mut f = std::fs::OpenOptions::new()
                                .write(true)
                                .truncate(true)
                                .open(&w1)
                                .unwrap();
                            std::io::Write::write_all(&mut f, b"ALT-0200").unwrap();
                            f.set_modified(prior_mtime).unwrap();
                            drop(f);
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let wo_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    std::fs::set_permissions(&w1, std::fs::Permissions::from_mode(0o600)).unwrap();
                    assert_eq!(
                        std::fs::read_to_string(&w1).unwrap(),
                        "ALT-0200",
                        "0200 equal-length in-place edit must be preserved on rollback ({wo_err:#})"
                    );
                    assert!(
                        format!("{wo_err:#}").contains("original --markdown-output preserved"),
                        "retained 0200 original must be reported: {wo_err:#}"
                    );
                }

                // Two back-to-back concurrent replacements during rollback (writer A wins right
                // before quarantine, writer B wins right after quarantine) must preserve all three
                // files (B at destination, A in undo slot, original in backup) with zero data loss.
                {
                    let dbl_dir = root.join("rollback-double-replacement");
                    std::fs::create_dir_all(&dbl_dir).unwrap();
                    let r1 = dbl_dir.join("first.md");
                    let r2 = dbl_dir.join("second.json");
                    std::fs::write(&r1, "orig-O").unwrap();
                    let d1 = super::resolve_report_destination(&r1, "--markdown-output", &dbl_dir)
                        .unwrap();
                    let d2 =
                        super::resolve_report_destination(&r2, "--json-output", &dbl_dir).unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-P",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut injected_second_fail = false;
                    let mut injected_a_and_b = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !injected_second_fail {
                            injected_second_fail = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && !injected_a_and_b {
                            injected_a_and_b = true;
                            // Writer A replaces `r1` right before quarantine moves `r1` out.
                            let writer_a = dbl_dir.join("writer-a.tmp");
                            std::fs::write(&writer_a, "writer-A").unwrap();
                            std::fs::rename(&writer_a, &r1).unwrap();
                            let moved = super::rename_noreplace_path(from, to);
                            // Writer B installs `B` at `r1` immediately after quarantine vacates it.
                            let writer_b = dbl_dir.join("writer-b.tmp");
                            std::fs::write(&writer_b, "writer-B").unwrap();
                            std::fs::rename(&writer_b, &r1).unwrap();
                            return moved;
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let dbl_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    assert_eq!(std::fs::read_to_string(&r1).unwrap(), "writer-B");
                    let msg = format!("{dbl_err:#}");
                    assert!(
                        msg.contains("original --markdown-output preserved")
                            && msg.contains("concurrent --markdown-output update preserved")
                            && msg.contains("not restored over"),
                        "both original and writer-A recovery paths must be reported: {msg}"
                    );
                    let remaining: Vec<String> = std::fs::read_dir(&dbl_dir)
                        .unwrap()
                        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
                        .collect();
                    assert!(remaining.contains(&"orig-O".to_string()), "{remaining:?}");
                    assert!(remaining.contains(&"writer-A".to_string()), "{remaining:?}");
                    assert!(remaining.contains(&"writer-B".to_string()), "{remaining:?}");
                }

                // Failing permission sync (both pre-exchange and post-exchange) must propagate an
                // error rather than exiting 0 with stale permissions, rolling back on post-exchange.
                for fail_post_exchange in [false, true] {
                    let perm_dir = root.join(format!("perm-sync-eio-{fail_post_exchange}"));
                    std::fs::create_dir_all(&perm_dir).unwrap();
                    let p_md = perm_dir.join("out.md");
                    std::fs::write(&p_md, "old-perm").unwrap();
                    std::fs::set_permissions(&p_md, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                    let d1 =
                        super::resolve_report_destination(&p_md, "--markdown-output", &perm_dir)
                            .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        p_md.as_path(),
                        "--markdown-output",
                        "new-perm",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    if !fail_post_exchange {
                        std::fs::set_permissions(&p_md, std::fs::Permissions::from_mode(0o600))
                            .unwrap();
                    }
                    let mut chmod_done = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
                        if fail_post_exchange && from == p_md.as_path() && !chmod_done {
                            chmod_done = true;
                            std::fs::set_permissions(&p_md, std::fs::Permissions::from_mode(0o600))
                                .unwrap();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut hook_exchange = |left: &std::path::Path, right: &std::path::Path| {
                        if fail_post_exchange && right == p_md.as_path() && !chmod_done {
                            chmod_done = true;
                            std::fs::set_permissions(&p_md, std::fs::Permissions::from_mode(0o600))
                                .unwrap();
                        }
                        super::rename_exchange_path(left, right)
                    };
                    let mut fail_perms = |_: &std::fs::File, _: std::fs::Permissions| {
                        Err(std::io::Error::other("injected fchmod EIO"))
                    };
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut hook_exchange,
                        apply_permissions: &mut fail_perms,
                    };
                    let perm_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("permission sync EIO must fail closed");
                    drop(st);
                    assert!(
                        format!("{perm_err:#}").contains("failed to preserve permissions"),
                        "{perm_err:#}"
                    );
                    assert_eq!(std::fs::read_to_string(&p_md).unwrap(), "old-perm");
                    assert_eq!(
                        std::fs::metadata(&p_md).unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                }

                // Replacing a staged temp file before publication (or right at exchange) must never
                // publish the unrelated file or delete the user's original report.
                for inject_at_exchange in [false, true] {
                    let st_dir = root.join(format!("staging-tamper-{inject_at_exchange}"));
                    std::fs::create_dir_all(&st_dir).unwrap();
                    let s_md = st_dir.join("out.md");
                    std::fs::write(&s_md, "original-keep").unwrap();
                    let d1 = super::resolve_report_destination(&s_md, "--markdown-output", &st_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        s_md.as_path(),
                        "--markdown-output",
                        "expected-report",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    let staged_tmp = match &st[0].target {
                        super::StagedTarget::Temp { tmp_path, .. } => tmp_path.clone(),
                        super::StagedTarget::Direct(_) => unreachable!(),
                    };
                    let replace_staged = || {
                        let rogue = st_dir.join("rogue.tmp");
                        std::fs::write(&rogue, "unrelated-rogue-content").unwrap();
                        std::fs::rename(&rogue, &staged_tmp).unwrap();
                    };
                    if !inject_at_exchange {
                        replace_staged();
                    }
                    let mut tampered = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
                        if inject_at_exchange && from == staged_tmp.as_path() && !tampered {
                            tampered = true;
                            replace_staged();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut hook_exchange = |left: &std::path::Path, right: &std::path::Path| {
                        if inject_at_exchange && left == staged_tmp.as_path() && !tampered {
                            tampered = true;
                            replace_staged();
                        }
                        super::rename_exchange_path(left, right)
                    };
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut hook_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let tamper_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("tampered staging file must fail closed");
                    drop(st);
                    assert!(
                        format!("{tamper_err:#}").contains("staging file"),
                        "{tamper_err:#}"
                    );
                    if inject_at_exchange {
                        assert!(
                            format!("{tamper_err:#}")
                                .contains("original --markdown-output preserved"),
                            "original must be retained and reported: {tamper_err:#}"
                        );
                        let all_contents: Vec<String> = std::fs::read_dir(&st_dir)
                            .unwrap()
                            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
                            .collect();
                        assert!(
                            all_contents.contains(&"original-keep".to_string()),
                            "original must survive on disk: {all_contents:?}"
                        );
                    } else {
                        assert_eq!(std::fs::read_to_string(&s_md).unwrap(), "original-keep");
                        assert_eq!(
                            std::fs::read_to_string(&staged_tmp).unwrap(),
                            "unrelated-rogue-content",
                            "Drop must not delete a foreign file placed at the staging path"
                        );
                    }
                }

                // Renaming the staged temp aside (keeping `nlink == 1`) and planting a foreign
                // file right at `exchange`/`noreplace` must fail closed for both existing and new
                // destinations, never exiting `Ok` or deleting the original backup.
                for existed_dest in [true, false] {
                    let aside_dir = root.join(format!("staging-rename-aside-{existed_dest}"));
                    std::fs::create_dir_all(&aside_dir).unwrap();
                    let dest_path = aside_dir.join("out.md");
                    if existed_dest {
                        std::fs::write(&dest_path, "orig-aside").unwrap();
                    }
                    let d1 = super::resolve_report_destination(
                        &dest_path,
                        "--markdown-output",
                        &aside_dir,
                    )
                    .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        dest_path.as_path(),
                        "--markdown-output",
                        "expected-aside",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    let staged_tmp = match &st[0].target {
                        super::StagedTarget::Temp { tmp_path, .. } => tmp_path.clone(),
                        super::StagedTarget::Direct(_) => unreachable!(),
                    };
                    let saved = aside_dir.join("saved-staged");
                    let planted = std::cell::Cell::new(false);
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if from == staged_tmp.as_path() && !planted.get() {
                            planted.set(true);
                            std::fs::rename(&staged_tmp, &saved).unwrap();
                            std::fs::write(&staged_tmp, "foreign").unwrap();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut hook_exchange = |left: &std::path::Path, right: &std::path::Path| {
                        if left == staged_tmp.as_path() && !planted.get() {
                            planted.set(true);
                            std::fs::rename(&staged_tmp, &saved).unwrap();
                            std::fs::write(&staged_tmp, "foreign").unwrap();
                        }
                        super::rename_exchange_path(left, right)
                    };
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut hook_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let aside_err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("rename-aside staging replacement must fail closed");
                    drop(st);
                    assert!(
                        format!("{aside_err:#}").contains("staging file"),
                        "{aside_err:#}"
                    );
                    if existed_dest {
                        assert!(
                            format!("{aside_err:#}")
                                .contains("original --markdown-output preserved"),
                            "{aside_err:#}"
                        );
                        let all_contents: Vec<String> = std::fs::read_dir(&aside_dir)
                            .unwrap()
                            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
                            .collect();
                        assert!(
                            all_contents.contains(&"orig-aside".to_string()),
                            "original must survive: {all_contents:?}"
                        );
                    }
                }

                // Replacing a parked backup with another writer's file must neither delete that
                // file on commit nor install it into the destination on rollback.
                for fail_second in [false, true] {
                    let bak_dir = root.join(format!("backup-replaced-{fail_second}"));
                    std::fs::create_dir_all(&bak_dir).unwrap();
                    let r1 = bak_dir.join("first.md");
                    let r2 = bak_dir.join("second.json");
                    std::fs::write(&r1, "orig-r1").unwrap();
                    let d1 = super::resolve_report_destination(&r1, "--markdown-output", &bak_dir)
                        .unwrap();
                    let d2 =
                        super::resolve_report_destination(&r2, "--json-output", &bak_dir).unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-r1",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let r1_tmp = match &st[0].target {
                        super::StagedTarget::Temp { tmp_path, .. } => tmp_path.clone(),
                        super::StagedTarget::Direct(_) => unreachable!(),
                    };
                    let saved_orig = bak_dir.join("saved-original");
                    let mut replaced_bak = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !replaced_bak {
                            replaced_bak = true;
                            let bak_path = if r1_tmp.exists() {
                                r1_tmp.clone()
                            } else {
                                std::fs::read_dir(&bak_dir)
                                    .unwrap()
                                    .map(|e| e.unwrap().path())
                                    .find(|p| {
                                        p.file_name().is_some_and(|n| {
                                            n.to_string_lossy().starts_with(".gnr8-report-bak-")
                                        })
                                    })
                                    .unwrap()
                            };
                            std::fs::rename(&bak_path, &saved_orig).unwrap();
                            std::fs::write(&bak_path, "another writer's file").unwrap();
                            if fail_second {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::AlreadyExists,
                                    "injected EEXIST on second report",
                                ));
                            }
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let res = super::publish_staged_reports_with(&mut st, &forb, &mut ops);
                    drop(st);
                    let all_contents: Vec<String> = std::fs::read_dir(&bak_dir)
                        .unwrap()
                        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
                        .collect();
                    assert!(
                        all_contents.contains(&"another writer's file".to_string()),
                        "foreign file placed at backup path must not be deleted: {all_contents:?}"
                    );
                    if fail_second {
                        let err = res.expect_err("failed second report must error");
                        assert!(
                            format!("{err:#}").contains("backup at")
                                && format!("{err:#}").contains("was replaced concurrently"),
                            "replaced backup must surface a recovery warning: {err:#}"
                        );
                        assert_ne!(
                            std::fs::read_to_string(&r1).unwrap(),
                            "another writer's file",
                            "rollback must never install another writer's file into destination"
                        );
                    } else {
                        res.expect("commit with replaced backup must still succeed safely");
                    }
                }

                // A concurrent `chmod 0644` on the staged temp file between staging and publish
                // must be reconciled back to the destination's `0600` mode rather than trusting
                // cached permissions.
                {
                    let chmod_dir = root.join("staging-chmod-reconcile");
                    std::fs::create_dir_all(&chmod_dir).unwrap();
                    let target = chmod_dir.join("secret.md");
                    std::fs::write(&target, "secret-old").unwrap();
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                    let d1 =
                        super::resolve_report_destination(&target, "--markdown-output", &chmod_dir)
                            .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        target.as_path(),
                        "--markdown-output",
                        "secret-new",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    let staged_tmp = match &st[0].target {
                        super::StagedTarget::Temp { tmp_path, .. } => tmp_path.clone(),
                        super::StagedTarget::Direct(_) => unreachable!(),
                    };
                    std::fs::set_permissions(&staged_tmp, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                    let mut real_noreplace = super::rename_noreplace_path;
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut real_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect("reconciled staging permissions must publish cleanly");
                    drop(st);
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "secret-new");
                    assert_eq!(
                        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                        0o600,
                        "widened staging permissions must be reconciled back to 0600"
                    );
                }

                // Widening permissions on a newly created report's staged file before publication
                // must also be reconciled back to its initial umask-applied mode.
                {
                    let new_chmod_dir = root.join("new-staging-chmod-reconcile");
                    std::fs::create_dir_all(&new_chmod_dir).unwrap();
                    let target = new_chmod_dir.join("fresh.md");
                    let d1 = super::resolve_report_destination(
                        &target,
                        "--markdown-output",
                        &new_chmod_dir,
                    )
                    .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        target.as_path(),
                        "--markdown-output",
                        "fresh-body",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    let (staged_tmp, expected_mode) = match &st[0].target {
                        super::StagedTarget::Temp {
                            tmp_path,
                            initial_perms,
                            ..
                        } => (tmp_path.clone(), initial_perms.mode() & 0o777),
                        super::StagedTarget::Direct(_) => unreachable!(),
                    };
                    let widened_mode = if expected_mode == 0o777 { 0o600 } else { 0o777 };
                    std::fs::set_permissions(
                        &staged_tmp,
                        std::fs::Permissions::from_mode(widened_mode),
                    )
                    .unwrap();
                    let mut real_noreplace = super::rename_noreplace_path;
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut real_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect("reconciled new-report permissions must publish cleanly");
                    drop(st);
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "fresh-body");
                    assert_eq!(
                        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                        expected_mode,
                        "widened new-report staging permissions must be reconciled back"
                    );
                }

                // Tampering with or removing the swapped-out backup right after `exchange` must
                // neither install a foreign file at the destination nor delete the destination.
                // Tampering with or removing the swapped-out backup right after `exchange` —
                // whether renaming the original aside, removing it, OR atomically renaming a
                // foreign file over it (dropping the original's nlink to 0) — must neither
                // install the foreign file at the destination nor delete the destination.
                #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                for mode in ["rename-aside-and-write", "rename-aside-only", "rename-over"] {
                    let post_ex_dir = root.join(format!("post-exchange-bak-tamper-{mode}"));
                    std::fs::create_dir_all(&post_ex_dir).unwrap();
                    let target = post_ex_dir.join("out.md");
                    std::fs::write(&target, "original").unwrap();
                    let d1 = super::resolve_report_destination(
                        &target,
                        "--markdown-output",
                        &post_ex_dir,
                    )
                    .unwrap();
                    let forb = vec![d1.path().to_path_buf()];
                    let mut st = vec![super::stage_one_report(
                        target.as_path(),
                        "--markdown-output",
                        "published",
                        d1,
                        &forb,
                    )
                    .unwrap()];
                    let saved = post_ex_dir.join("saved-orig");
                    let mut done = false;
                    let mut real_noreplace = super::rename_noreplace_path;
                    let mut hook_exchange = |left: &std::path::Path, right: &std::path::Path| {
                        let res = super::rename_exchange_path(left, right);
                        if res.is_ok() && !done {
                            done = true;
                            match mode {
                                "rename-aside-and-write" => {
                                    std::fs::rename(left, &saved).unwrap();
                                    std::fs::write(left, "other").unwrap();
                                }
                                "rename-aside-only" => {
                                    std::fs::rename(left, &saved).unwrap();
                                }
                                "rename-over" => {
                                    let foreign = post_ex_dir.join("foreign.tmp");
                                    std::fs::write(&foreign, "other").unwrap();
                                    std::fs::rename(&foreign, left).unwrap();
                                }
                                _ => unreachable!(),
                            }
                        }
                        res
                    };
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut real_noreplace,
                        exchange: &mut hook_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("post-exchange backup tampering must fail closed");
                    drop(st);
                    let msg = format!("{err:#}");
                    if mode == "rename-aside-only" {
                        assert!(
                            msg.contains("disappeared concurrently"),
                            "expected accurate missing-backup warning: {msg}"
                        );
                    } else {
                        assert!(
                            msg.contains("unverified file at") && msg.contains("was preserved"),
                            "expected accurate unverified-file warning ({mode}): {msg}"
                        );
                    }
                    assert!(
                        target.exists(),
                        "destination must never be deleted when backup disappeared ({mode})"
                    );
                    assert_ne!(
                        std::fs::read_to_string(&target).unwrap(),
                        "other",
                        "foreign replacement at backup path must never be installed ({mode})"
                    );
                }

                // Concurrent writes to a parked undo slot (either via a retained writable
                // descriptor or by replacing the undo slot's inode during backup quarantine)
                // must be detected before disposal and preserved with a recovery note.
                for replace_undo in [false, true] {
                    let undo_dir = root.join(format!("rollback-undo-mutated-{replace_undo}"));
                    std::fs::create_dir_all(&undo_dir).unwrap();
                    let r1 = undo_dir.join("first.md");
                    let r2 = undo_dir.join("second.json");
                    std::fs::write(&r1, "orig-u").unwrap();
                    let d1 = super::resolve_report_destination(&r1, "--markdown-output", &undo_dir)
                        .unwrap();
                    let d2 =
                        super::resolve_report_destination(&r2, "--json-output", &undo_dir).unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-u",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut retained_fd: Option<std::fs::File> = None;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut failed_r2 = false;
                    let mut mutated_undo = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            retained_fd =
                                Some(std::fs::OpenOptions::new().write(true).open(&r1).unwrap());
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            let moved = super::rename_noreplace_path(from, to);
                            if moved.is_ok() {
                                parked_undo = Some(to.to_path_buf());
                            }
                            return moved;
                        }
                        if to == r1.as_path() && !mutated_undo {
                            mutated_undo = true;
                            if replace_undo {
                                let slot = parked_undo.as_ref().unwrap();
                                let repl = undo_dir.join("undo-repl.tmp");
                                std::fs::write(&repl, "undo-replaced-inode").unwrap();
                                std::fs::rename(&repl, slot).unwrap();
                            } else {
                                use std::io::{Seek, SeekFrom, Write};
                                let f = retained_fd.as_mut().unwrap();
                                f.seek(SeekFrom::Start(0)).unwrap();
                                f.write_all(b"EDIT!").unwrap();
                                f.flush().unwrap();
                            }
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(retained_fd);
                    drop(st);
                    assert_eq!(std::fs::read_to_string(&r1).unwrap(), "orig-u");
                    assert!(
                        format!("{err:#}")
                            .contains("concurrent --markdown-output update preserved"),
                        "mutated undo slot must be preserved & reported: {err:#}"
                    );
                    let slot = parked_undo.expect("undo slot must have been captured");
                    let expected_undo = if replace_undo {
                        "undo-replaced-inode"
                    } else {
                        "EDIT!"
                    };
                    assert_eq!(
                        std::fs::read_to_string(&slot).unwrap(),
                        expected_undo,
                        "concurrent undo-slot update must not be deleted"
                    );
                }

                // Widening a newly created staging file's mode during `write_all` must NOT widen
                // `initial_perms` (captured immediately after `open`), and a write failure after
                // another writer replaces the staging path must NOT delete the replacement.
                {
                    let stage_race_dir = root.join("staging-open-and-cleanup");
                    std::fs::create_dir_all(&stage_race_dir).unwrap();
                    let mut pre_write_mode = 0u32;
                    let staged_ok = super::create_staged_temp_file_with(
                        &stage_race_dir,
                        "--markdown-output",
                        None,
                        &[],
                        &mut |file, path| {
                            pre_write_mode = file.metadata()?.permissions().mode() & 0o777;
                            let widened = if pre_write_mode == 0o777 {
                                0o600
                            } else {
                                0o777
                            };
                            std::fs::set_permissions(
                                path,
                                std::fs::Permissions::from_mode(widened),
                            )?;
                            std::io::Write::write_all(file, b"body")?;
                            std::io::Write::flush(file)
                        },
                    )
                    .expect("staging write succeeds");
                    assert_eq!(
                        staged_ok.initial_perms.mode() & 0o777,
                        pre_write_mode,
                        "initial_perms must reflect creation mode before write_all"
                    );
                    let _ = std::fs::remove_file(&staged_ok.tmp_path);

                    let mut replaced_path: Option<PathBuf> = None;
                    let stage_err = super::create_staged_temp_file_with(
                        &stage_race_dir,
                        "--markdown-output",
                        None,
                        &[],
                        &mut |_file, path| {
                            let foreign = stage_race_dir.join("foreign-during-write.tmp");
                            std::fs::write(&foreign, "foreign-keep")?;
                            std::fs::rename(&foreign, path)?;
                            replaced_path = Some(path.to_path_buf());
                            Err(std::io::Error::other("injected EFBIG"))
                        },
                    );
                    assert!(stage_err.is_err(), "injected write error must fail staging");
                    let replaced_path = replaced_path.expect("staging path must be captured");
                    assert_eq!(
                        std::fs::read_to_string(&replaced_path).unwrap(),
                        "foreign-keep",
                        "staging error cleanup must not delete a foreign file at the staging path"
                    );

                    // A normal write error on an unreplaced staging file removes our temp file.
                    let clean_err_dir = stage_race_dir.join("normal-write-err");
                    std::fs::create_dir_all(&clean_err_dir).unwrap();
                    let mut created_tmp: Option<PathBuf> = None;
                    let normal_err = super::create_staged_temp_file_with(
                        &clean_err_dir,
                        "--markdown-output",
                        None,
                        &[],
                        &mut |_file, path| {
                            created_tmp = Some(path.to_path_buf());
                            Err(std::io::Error::other("injected write failure"))
                        },
                    );
                    assert!(normal_err.is_err());
                    let created_tmp = created_tmp.expect("temp path must be captured");
                    assert!(
                        !created_tmp.exists(),
                        "staging error cleanup must remove our own unreplaced temp file"
                    );
                }

                // When backup quarantine fails (or quarantined backup is replaced before restore)
                // and the parked undo slot was concurrently replaced with an unrelated file,
                // rollback must NOT install that unrelated file at the destination and must
                // preserve it with a recovery note.
                {
                    let putback_dir = root.join("rollback-putback-undo-replaced");
                    std::fs::create_dir_all(&putback_dir).unwrap();
                    let r1 = putback_dir.join("first.md");
                    let r2 = putback_dir.join("second.json");
                    std::fs::write(&r1, "orig-pb").unwrap();
                    let d1 =
                        super::resolve_report_destination(&r1, "--markdown-output", &putback_dir)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&r2, "--json-output", &putback_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-pb",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut failed_r2 = false;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut replaced_undo_on_bak = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            parked_undo = Some(to.to_path_buf());
                            return super::rename_noreplace_path(from, to);
                        }
                        if !replaced_undo_on_bak
                            && from != r1.as_path()
                            && to != r1.as_path()
                            && to != r2.as_path()
                        {
                            if let Some(slot) = parked_undo.as_ref() {
                                replaced_undo_on_bak = true;
                                let repl = putback_dir.join("unrelated-undo.tmp");
                                std::fs::write(&repl, "unrelated-undo").unwrap();
                                std::fs::rename(&repl, slot).unwrap();
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    "injected backup quarantine failure",
                                ));
                            }
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    assert!(
                        !r1.exists(),
                        "unrelated replacement in undo slot must not be restored over destination"
                    );
                    let slot = parked_undo.expect("undo slot must be captured");
                    assert_eq!(
                        std::fs::read_to_string(&slot).unwrap(),
                        "unrelated-undo",
                        "unrelated undo slot file must remain preserved"
                    );
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("concurrent --markdown-output update preserved")
                            && msg.contains("not restored over")
                            && msg.contains("injected backup quarantine failure"),
                        "put-back revalidation must report preserved unrelated undo slot and quarantine cause: {msg}"
                    );
                    assert!(
                        !msg.contains("was left untouched"),
                        "quarantine failure after parking final_path must not claim destination was left untouched: {msg}"
                    );

                    // Direct check of `restore_verified_backup` when `verified_bak` mismatches
                    // `bak_identity` and `undo_slot` was also replaced concurrently.
                    let direct_dir = putback_dir.join("direct-restore-mismatch");
                    std::fs::create_dir_all(&direct_dir).unwrap();
                    let dest_d = direct_dir.join("dest.md");
                    let our_pub = direct_dir.join("our-pub");
                    std::fs::write(&our_pub, "pub-direct").unwrap();
                    let our_file = std::fs::File::open(&our_pub).unwrap();
                    let our_id = super::any_inode_identity(&our_pub).unwrap();
                    let wrong_bak = direct_dir.join("wrong-bak");
                    std::fs::write(&wrong_bak, "wrong-bak").unwrap();
                    let wrong_bak_id = super::any_inode_identity(&wrong_bak).unwrap();
                    let expected_bak_id = (wrong_bak_id.0, wrong_bak_id.1.wrapping_add(1));
                    let replaced_undo = direct_dir.join("undo-slot");
                    std::fs::write(&replaced_undo, "unrelated-direct").unwrap();
                    let mut guard = super::PublishedBackup {
                        label: "--markdown-output".to_string(),
                        backup_description: "original",
                        final_path: dest_d.clone(),
                        backup: None,
                        published_identity: Some(super::PublishedIdentity::Unix {
                            file: our_file,
                            dev: our_id.0,
                            ino: our_id.1,
                            bytes: b"pub-direct".to_vec(),
                        }),
                    };
                    let mut real_noreplace = super::rename_noreplace_path;
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut real_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let note = guard
                        .restore_verified_backup(
                            &wrong_bak,
                            &expected_bak_id,
                            Some(replaced_undo.clone()),
                            &mut ops,
                        )
                        .expect("mismatched quarantined backup must return a recovery note");
                    assert!(
                        !dest_d.exists(),
                        "unrelated undo slot must not be restored over destination on verified_bak mismatch"
                    );
                    assert_eq!(
                        std::fs::read_to_string(&replaced_undo).unwrap(),
                        "unrelated-direct"
                    );
                    assert!(
                        note.contains("concurrent --markdown-output update preserved")
                            && note.contains("not restored over"),
                        "restore_verified_backup must report preserved unrelated undo slot: {note}"
                    );
                }

                // If the parked undo slot disappears before post-restore cleanup, report that it
                // disappeared rather than claiming a nonexistent path was preserved.
                {
                    let vanish_dir = root.join("rollback-undo-vanished");
                    std::fs::create_dir_all(&vanish_dir).unwrap();
                    let r1 = vanish_dir.join("first.md");
                    let r2 = vanish_dir.join("second.json");
                    std::fs::write(&r1, "orig-vanish").unwrap();
                    let d1 =
                        super::resolve_report_destination(&r1, "--markdown-output", &vanish_dir)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&r2, "--json-output", &vanish_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-vanish",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut failed_r2 = false;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut removed_undo = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            parked_undo = Some(to.to_path_buf());
                        }
                        if to == r1.as_path() && !removed_undo {
                            removed_undo = true;
                            let slot = parked_undo.as_ref().unwrap();
                            std::fs::remove_file(slot).unwrap();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    assert_eq!(std::fs::read_to_string(&r1).unwrap(), "orig-vanish");
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("disappeared concurrently")
                            && !msg.contains("concurrent --markdown-output update preserved"),
                        "vanished undo slot must report disappearance, not preservation: {msg}"
                    );
                }

                // Concurrent pathname replacement during `matches_published_identity` byte reading
                // must fail verification (re-checking pathname identity after reading the pinned
                // descriptor).
                {
                    let midread_dir = root.join("matches-identity-midread-replace");
                    std::fs::create_dir_all(&midread_dir).unwrap();
                    let target = midread_dir.join("slot");
                    std::fs::write(&target, "same-len-orig").unwrap();
                    let file = std::fs::File::open(&target).unwrap();
                    let (dev, ino) = super::any_inode_identity(&target).unwrap();
                    let mut expected = super::PublishedIdentity::Unix {
                        file,
                        dev,
                        ino,
                        bytes: b"same-len-orig".to_vec(),
                    };
                    let replaced = midread_dir.join("replacement");
                    let matched =
                        super::matches_published_identity_with(&target, &mut expected, |f| {
                            let data = super::read_file_from_start(f)?;
                            // Replace the pathname with an unrelated same-length file before read
                            // verification returns.
                            std::fs::write(&replaced, "same-len-next")?;
                            std::fs::rename(&replaced, &target)?;
                            Ok(data)
                        });
                    assert!(
                        !matched,
                        "pathname replacement during byte verification must fail identity check"
                    );
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "same-len-next");
                }

                // When the quarantined backup disappears immediately before the restore rename,
                // rollback must report disappearance accurately (never claiming the nonexistent
                // backup is preserved) and recover via the verified undo slot instead of deleting
                // it. When restore fails because a concurrent file occupies the destination, both
                // the intact backup and verified undo slot must remain preserved on disk.
                for bak_vanishes in [true, false] {
                    let fail_dir = root.join(if bak_vanishes {
                        "rollback-restore-bak-vanished"
                    } else {
                        "rollback-restore-dest-occupied"
                    });
                    std::fs::create_dir_all(&fail_dir).unwrap();
                    let r1 = fail_dir.join("first.md");
                    let r2 = fail_dir.join("second.json");
                    std::fs::write(&r1, "orig-rf").unwrap();
                    let d1 = super::resolve_report_destination(&r1, "--markdown-output", &fail_dir)
                        .unwrap();
                    let d2 =
                        super::resolve_report_destination(&r2, "--json-output", &fail_dir).unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-rf",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut failed_r2 = false;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut captured_bak: Option<PathBuf> = None;
                    let mut injected_restore = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            parked_undo = Some(to.to_path_buf());
                        }
                        if to == r1.as_path() && !injected_restore {
                            injected_restore = true;
                            captured_bak = Some(from.to_path_buf());
                            if bak_vanishes {
                                std::fs::remove_file(from).unwrap();
                            } else {
                                std::fs::write(&r1, "concurrent-dest").unwrap();
                            }
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    let msg = format!("{err:#}");
                    let undo = parked_undo.expect("undo slot must be captured");
                    let bak = captured_bak.expect("verified backup path must be captured");
                    if bak_vanishes {
                        assert!(
                            msg.contains("disappeared concurrently")
                                && msg.contains("kept published --markdown-output")
                                && !msg.contains("original --markdown-output preserved at"),
                            "vanished backup on restore failure must report disappearance and kept published file: {msg}"
                        );
                        assert_eq!(
                            std::fs::read_to_string(&r1).unwrap(),
                            "pub-rf",
                            "verified undo slot must restore destination when backup vanished"
                        );
                    } else {
                        assert_eq!(std::fs::read_to_string(&r1).unwrap(), "concurrent-dest");
                        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "orig-rf");
                        assert_eq!(
                            std::fs::read_to_string(&undo).unwrap(),
                            "pub-rf",
                            "verified undo slot must be retained when restore failed with EEXIST"
                        );
                        assert!(
                            msg.contains("original --markdown-output preserved at")
                                && msg.contains("published --markdown-output preserved at")
                                && msg.contains("restore failed:"),
                            "both intact backup and retained undo must be reported with causes: {msg}"
                        );
                    }
                }

                // Cover backup replacement during quarantine (confirming no misleading
                // `was left untouched` suffix) and swapping the undo slot inside put-back's
                // rename (confirming post-restore verification catches the mismatch).
                {
                    let extra_dir = root.join("rollback-putback-postverify-and-replaced-bak");
                    std::fs::create_dir_all(&extra_dir).unwrap();
                    let r1 = extra_dir.join("first.md");
                    let r2 = extra_dir.join("second.json");
                    std::fs::write(&r1, "orig-ex").unwrap();
                    let d1 =
                        super::resolve_report_destination(&r1, "--markdown-output", &extra_dir)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&r2, "--json-output", &extra_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-ex",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let mut failed_r2 = false;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut replaced_bak = false;
                    let mut swapped_putback = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            parked_undo = Some(to.to_path_buf());
                            return super::rename_noreplace_path(from, to);
                        }
                        if !replaced_bak
                            && parked_undo.is_some()
                            && from != r1.as_path()
                            && to != r1.as_path()
                            && to != r2.as_path()
                        {
                            replaced_bak = true;
                            let repl = extra_dir.join("replaced-bak.tmp");
                            std::fs::write(&repl, "replaced-bak").unwrap();
                            std::fs::rename(&repl, from).unwrap();
                            return super::rename_noreplace_path(from, to);
                        }
                        if to == r1.as_path() && !swapped_putback {
                            swapped_putback = true;
                            let repl = extra_dir.join("swapped-putback.tmp");
                            std::fs::write(&repl, "swapped-during-putback").unwrap();
                            std::fs::rename(&repl, from).unwrap();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("was replaced concurrently")
                            && !msg.contains("was left untouched"),
                        "replaced backup quarantine error must not claim destination was left untouched: {msg}"
                    );
                    assert!(
                        msg.contains("did not match expected published"),
                        "post-restore put-back verification must report swap inside rename: {msg}"
                    );
                }

                // Swapping the quarantined backup slot right inside the final restore rename must
                // surface a recovery warning rather than claiming a clean rollback.
                {
                    let qswap_dir = root.join("rollback-quarantined-bak-swap");
                    std::fs::create_dir_all(&qswap_dir).unwrap();
                    let r1 = qswap_dir.join("first.md");
                    let r2 = qswap_dir.join("second.json");
                    std::fs::write(&r1, "orig-q").unwrap();
                    let d1 =
                        super::resolve_report_destination(&r1, "--markdown-output", &qswap_dir)
                            .unwrap();
                    let d2 = super::resolve_report_destination(&r2, "--json-output", &qswap_dir)
                        .unwrap();
                    let forb = vec![d1.path().to_path_buf(), d2.path().to_path_buf()];
                    let mut st = vec![
                        super::stage_one_report(
                            r1.as_path(),
                            "--markdown-output",
                            "pub-q",
                            d1,
                            &forb,
                        )
                        .unwrap(),
                        super::stage_one_report(r2.as_path(), "--json-output", "{}", d2, &forb)
                            .unwrap(),
                    ];
                    let saved_bak = qswap_dir.join("saved-verified-bak");
                    let mut failed_r2 = false;
                    let mut parked_undo: Option<PathBuf> = None;
                    let mut swapped_restore = false;
                    let mut hook_noreplace = |from: &std::path::Path, to: &std::path::Path| {
                        if to == r2.as_path() && !failed_r2 {
                            failed_r2 = true;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "injected EEXIST on second report",
                            ));
                        }
                        if from == r1.as_path() && parked_undo.is_none() {
                            parked_undo = Some(to.to_path_buf());
                        }
                        if to == r1.as_path() && !swapped_restore {
                            swapped_restore = true;
                            std::fs::rename(from, &saved_bak).unwrap();
                            std::fs::write(from, "other-in-restore").unwrap();
                        }
                        super::rename_noreplace_path(from, to)
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange = super::rename_exchange_path;
                    let mut apply_perms = super::apply_staged_permissions;
                    let mut ops = super::PublishOps {
                        noreplace: &mut hook_noreplace,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange,
                        apply_permissions: &mut apply_perms,
                    };
                    let err = super::publish_staged_reports_with(&mut st, &forb, &mut ops)
                        .expect_err("second publish failure must error");
                    drop(st);
                    let msg = format!("{err:#}");
                    let undo = parked_undo.expect("undo slot must be captured");
                    assert_eq!(
                        std::fs::read_to_string(&undo).unwrap(),
                        "pub-q",
                        "unverified restore must retain the verified undo slot"
                    );
                    assert!(
                        msg.contains("did not match expected")
                            && msg.contains("published --markdown-output preserved at"),
                        "post-restore identity mismatch must surface warning and retained undo: {msg}"
                    );
                }

                // Equal-length in-place edit through a retained descriptor during byte
                // verification must fail `matches_published_identity_with` (caught by nanosecond
                // ctime/mtime comparison).
                {
                    let inplace_dir = root.join("matches-identity-inplace-edit");
                    std::fs::create_dir_all(&inplace_dir).unwrap();
                    let target = inplace_dir.join("slot");
                    std::fs::write(&target, "same-len-orig").unwrap();
                    let reader = std::fs::File::open(&target).unwrap();
                    let mut writer = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&target)
                        .unwrap();
                    let (dev, ino) = super::any_inode_identity(&target).unwrap();
                    let mut expected = super::PublishedIdentity::Unix {
                        file: reader,
                        dev,
                        ino,
                        bytes: b"same-len-orig".to_vec(),
                    };
                    // Advance past one kernel timestamp tick so the in-place write strictly moves
                    // ctime/mtime while keeping `(dev, ino, len)` identical.
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    let matched =
                        super::matches_published_identity_with(&target, &mut expected, |f| {
                            use std::io::{Seek, SeekFrom, Write};
                            let data = super::read_file_from_start(f)?;
                            writer.seek(SeekFrom::Start(0))?;
                            writer.write_all(b"X")?;
                            writer.flush()?;
                            Ok(data)
                        });
                    assert!(
                        !matched,
                        "equal-length in-place edit during byte verification must fail identity check"
                    );
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "Xame-len-orig");
                }

                // Recovery-note accuracy checks:
                // (a) removing the quarantined backup slot immediately after quarantine must report
                //     disappearance (never "preserved at"),
                // (b) replacing the undo slot during a failed put-back rename must retain the
                //     underlying rename error,
                // (c) deleting the backup before rollback starts must report disappearance rather
                //     than replacement,
                // (d) removing the undo slot during verification must report disappearance rather
                //     than preservation.
                {
                    let notes_dir = root.join("rollback-note-accuracy");
                    std::fs::create_dir_all(&notes_dir).unwrap();

                    // (a) Backup slot disappears right after quarantine rename.
                    let qgone_dir = notes_dir.join("qbak-vanish");
                    std::fs::create_dir_all(&qgone_dir).unwrap();
                    let bak_a = qgone_dir.join("bak-a");
                    std::fs::write(&bak_a, "orig-a").unwrap();
                    let bak_a_id = super::any_inode_identity(&bak_a).unwrap();
                    let guard_a = super::PublishedBackup {
                        label: "--markdown-output".to_string(),
                        backup_description: "original",
                        final_path: qgone_dir.join("dest.md"),
                        backup: None,
                        published_identity: None,
                    };
                    let parked_a = super::ParkedBackup {
                        path: bak_a.clone(),
                        identity: bak_a_id,
                    };
                    let mut vanished_slot = false;
                    let mut hook_a = |from: &std::path::Path, to: &std::path::Path| {
                        let res = super::rename_noreplace_path(from, to);
                        if res.is_ok() && !vanished_slot {
                            vanished_slot = true;
                            std::fs::remove_file(to).unwrap();
                        }
                        res
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange_a = super::rename_exchange_path;
                    let mut apply_a = super::apply_staged_permissions;
                    let mut ops_a = super::PublishOps {
                        noreplace: &mut hook_a,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange_a,
                        apply_permissions: &mut apply_a,
                    };
                    let failure_a = guard_a
                        .quarantine_verified_backup(&parked_a, &[], &mut ops_a)
                        .expect_err("vanished quarantined backup must fail");
                    let note_a = match failure_a {
                        super::BackupQuarantineFailure::UnexpectedSlot { slot } => {
                            guard_a.describe_unexpected_backup_slot(&parked_a.path, &slot)
                        }
                        super::BackupQuarantineFailure::BackupUnusable { cause } => guard_a
                            .describe_backup_state(
                                &parked_a.path,
                                &parked_a.identity,
                                cause.as_deref(),
                            ),
                    };
                    assert!(
                        note_a.contains("disappeared concurrently")
                            && !note_a.contains("preserved at"),
                        "vanished quarantined slot must not claim preservation: {note_a}"
                    );

                    // (b) Undo slot replaced during a failed put-back rename retains the OS error.
                    let pb_dir = notes_dir.join("putback-replaced-on-err");
                    std::fs::create_dir_all(&pb_dir).unwrap();
                    let undo_b = pb_dir.join("undo-b");
                    std::fs::write(&undo_b, "pub-b").unwrap();
                    let file_b = std::fs::File::open(&undo_b).unwrap();
                    let id_b = super::any_inode_identity(&undo_b).unwrap();
                    let dest_b = pb_dir.join("dest-b.md");
                    let mut guard_b = super::PublishedBackup {
                        label: "--markdown-output".to_string(),
                        backup_description: "original",
                        final_path: dest_b.clone(),
                        backup: None,
                        published_identity: Some(super::PublishedIdentity::Unix {
                            file: file_b,
                            dev: id_b.0,
                            ino: id_b.1,
                            bytes: b"pub-b".to_vec(),
                        }),
                    };
                    let mut hook_b = |from: &std::path::Path, _to: &std::path::Path| {
                        let repl = pb_dir.join("repl-b.tmp");
                        std::fs::write(&repl, "other-b").unwrap();
                        std::fs::rename(&repl, from).unwrap();
                        Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "injected put-back EEXIST",
                        ))
                    };
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_exchange_b = super::rename_exchange_path;
                    let mut apply_b = super::apply_staged_permissions;
                    let mut ops_b = super::PublishOps {
                        noreplace: &mut hook_b,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_exchange_b,
                        apply_permissions: &mut apply_b,
                    };
                    let note_b = guard_b
                        .put_back_undo_slot(&undo_b, &mut ops_b)
                        .expect("failed put-back must return a recovery note");
                    assert!(
                        note_b.contains("concurrent --markdown-output update preserved")
                            && note_b.contains("injected put-back EEXIST"),
                        "replaced undo slot during failed put-back must keep rename error: {note_b}"
                    );

                    // (c) Backup deleted before rollback_existing starts reports disappearance.
                    let gone_pre_dir = notes_dir.join("bak-gone-pre-rollback");
                    std::fs::create_dir_all(&gone_pre_dir).unwrap();
                    let dest_c = gone_pre_dir.join("dest-c.md");
                    std::fs::write(&dest_c, "pub-c").unwrap();
                    let file_c = std::fs::File::open(&dest_c).unwrap();
                    let id_c = super::any_inode_identity(&dest_c).unwrap();
                    let missing_bak_c = gone_pre_dir.join("missing-bak");
                    let mut guard_c = super::PublishedBackup {
                        label: "--markdown-output".to_string(),
                        backup_description: "original",
                        final_path: dest_c.clone(),
                        backup: Some(super::ParkedBackup {
                            path: missing_bak_c,
                            identity: (id_c.0, id_c.1.wrapping_add(1)),
                        }),
                        published_identity: Some(super::PublishedIdentity::Unix {
                            file: file_c,
                            dev: id_c.0,
                            ino: id_c.1,
                            bytes: b"pub-c".to_vec(),
                        }),
                    };
                    let mut real_nr_c = super::rename_noreplace_path;
                    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                    let mut real_ex_c = super::rename_exchange_path;
                    let mut apply_c = super::apply_staged_permissions;
                    let mut ops_c = super::PublishOps {
                        noreplace: &mut real_nr_c,
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        exchange: &mut real_ex_c,
                        apply_permissions: &mut apply_c,
                    };
                    let bak_c = guard_c.backup.take().unwrap();
                    let note_c = guard_c
                        .rollback_existing(&bak_c, &[], &mut ops_c)
                        .expect("missing backup must return a recovery note");
                    assert!(
                        note_c.contains("disappeared concurrently")
                            && !note_c.contains("was replaced concurrently"),
                        "missing backup pre-check must report disappearance, not replacement: {note_c}"
                    );

                    // (d) Absent undo slot after verification failure reports disappearance.
                    let missing_undo = notes_dir.join("missing-undo-slot");
                    let note_d = guard_b.describe_unmatched_undo(&missing_undo, false, None);
                    assert!(
                        note_d.contains("disappeared concurrently")
                            && !note_d.contains("update preserved"),
                        "unmatched absent undo slot must report disappearance: {note_d}"
                    );

                    // (e) Replacing the quarantined undo slot right after `move_to_private_slot`
                    // in both `quarantine_published_target` and `rollback_new` must NOT install
                    // the unverified replacement back onto `final_path` and must return a warning.
                    {
                        let unv_dir = notes_dir.join("unverified-slot-no-putback");
                        std::fs::create_dir_all(&unv_dir).unwrap();
                        let dest_e = unv_dir.join("dest-e.md");
                        std::fs::write(&dest_e, "pub-e").unwrap();
                        let file_e = std::fs::File::open(&dest_e).unwrap();
                        let id_e = super::any_inode_identity(&dest_e).unwrap();
                        let bak_e = unv_dir.join("bak-e");
                        std::fs::write(&bak_e, "orig-e").unwrap();
                        let unv_bak_id = super::any_inode_identity(&bak_e).unwrap();
                        let mut guard_e = super::PublishedBackup {
                            label: "--markdown-output".to_string(),
                            backup_description: "original",
                            final_path: dest_e.clone(),
                            backup: None,
                            published_identity: Some(super::PublishedIdentity::Unix {
                                file: file_e,
                                dev: id_e.0,
                                ino: id_e.1,
                                bytes: b"pub-e".to_vec(),
                            }),
                        };
                        let parked_e = super::ParkedBackup {
                            path: bak_e.clone(),
                            identity: unv_bak_id,
                        };
                        let mut replaced_slot_e: Option<PathBuf> = None;
                        let mut hook_e = |from: &std::path::Path, to: &std::path::Path| {
                            let res = super::rename_noreplace_path(from, to);
                            if res.is_ok() && replaced_slot_e.is_none() {
                                let repl = unv_dir.join("repl-e.tmp");
                                std::fs::write(&repl, "unrelated-e").unwrap();
                                std::fs::rename(&repl, to).unwrap();
                                replaced_slot_e = Some(to.to_path_buf());
                            }
                            res
                        };
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        let mut real_ex_e = super::rename_exchange_path;
                        let mut apply_e = super::apply_staged_permissions;
                        let mut ops_e = super::PublishOps {
                            noreplace: &mut hook_e,
                            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                            exchange: &mut real_ex_e,
                            apply_permissions: &mut apply_e,
                        };
                        let note_e = guard_e
                            .quarantine_published_target(&parked_e, &[], &mut ops_e)
                            .expect_err("replaced undo slot in quarantine must error");
                        assert!(
                            !dest_e.exists(),
                            "unverified quarantined slot must not be renamed back onto destination"
                        );
                        let slot_e = replaced_slot_e.expect("slot path must be captured");
                        assert_eq!(std::fs::read_to_string(&slot_e).unwrap(), "unrelated-e");
                        assert!(
                            note_e.contains("concurrent --markdown-output update preserved")
                                && note_e.contains("not restored over"),
                            "quarantine_published_target must report preserved unverified slot: {note_e}"
                        );

                        // Same for `rollback_new`: must not install unrelated file & must warn.
                        let dest_n = unv_dir.join("dest-new.md");
                        std::fs::write(&dest_n, "pub-new").unwrap();
                        let file_n = std::fs::File::open(&dest_n).unwrap();
                        let id_n = super::any_inode_identity(&dest_n).unwrap();
                        let mut guard_n = super::PublishedBackup {
                            label: "--markdown-output".to_string(),
                            backup_description: "original",
                            final_path: dest_n.clone(),
                            backup: None,
                            published_identity: Some(super::PublishedIdentity::Unix {
                                file: file_n,
                                dev: id_n.0,
                                ino: id_n.1,
                                bytes: b"pub-new".to_vec(),
                            }),
                        };
                        let mut replaced_slot_n: Option<PathBuf> = None;
                        let mut hook_n = |from: &std::path::Path, to: &std::path::Path| {
                            let res = super::rename_noreplace_path(from, to);
                            if res.is_ok() && replaced_slot_n.is_none() {
                                let repl = unv_dir.join("repl-n.tmp");
                                std::fs::write(&repl, "unrelated-new").unwrap();
                                std::fs::rename(&repl, to).unwrap();
                                replaced_slot_n = Some(to.to_path_buf());
                            }
                            res
                        };
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        let mut real_ex_n = super::rename_exchange_path;
                        let mut apply_n = super::apply_staged_permissions;
                        let mut ops_n = super::PublishOps {
                            noreplace: &mut hook_n,
                            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                            exchange: &mut real_ex_n,
                            apply_permissions: &mut apply_n,
                        };
                        let note_n = guard_n
                            .rollback_new(&[], &mut ops_n)
                            .expect("replaced undo slot in rollback_new must return a warning");
                        assert!(
                            !dest_n.exists(),
                            "rollback_new must not install unverified slot at destination"
                        );
                        let slot_n = replaced_slot_n.expect("slot path must be captured");
                        assert_eq!(std::fs::read_to_string(&slot_n).unwrap(), "unrelated-new");
                        assert!(
                            note_n.contains("concurrent --markdown-output update preserved")
                                && note_n.contains("not restored over"),
                            "rollback_new must report preserved unverified slot: {note_n}"
                        );
                    }

                    // (f) Deleting the backup during undo put-back in both `restore_verified_backup`
                    // and `rollback_existing` must report disappearance rather than claiming the
                    // deleted backup is preserved.
                    {
                        let del_dir = notes_dir.join("bak-deleted-during-putback");
                        std::fs::create_dir_all(&del_dir).unwrap();
                        let dest_f = del_dir.join("dest-f.md");
                        let bak_f = del_dir.join("bak-f");
                        let undo_f = del_dir.join("undo-f");
                        std::fs::write(&bak_f, "orig-f").unwrap();
                        std::fs::write(&undo_f, "pub-f").unwrap();
                        let del_bak_id = super::any_inode_identity(&bak_f).unwrap();
                        let file_f = std::fs::File::open(&undo_f).unwrap();
                        let undo_f_id = super::any_inode_identity(&undo_f).unwrap();
                        let mut guard_f = super::PublishedBackup {
                            label: "--markdown-output".to_string(),
                            backup_description: "original",
                            final_path: dest_f.clone(),
                            backup: None,
                            published_identity: Some(super::PublishedIdentity::Unix {
                                file: file_f,
                                dev: undo_f_id.0,
                                ino: undo_f_id.1,
                                bytes: b"pub-f".to_vec(),
                            }),
                        };
                        let mut failed_restore = false;
                        let mut hook_f = |from: &std::path::Path, to: &std::path::Path| {
                            if from == bak_f.as_path() && !failed_restore {
                                failed_restore = true;
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    "injected restore error",
                                ));
                            }
                            if from == undo_f.as_path() {
                                let _ = std::fs::remove_file(&bak_f);
                            }
                            super::rename_noreplace_path(from, to)
                        };
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        let mut real_ex_f = super::rename_exchange_path;
                        let mut apply_f = super::apply_staged_permissions;
                        let mut ops_f = super::PublishOps {
                            noreplace: &mut hook_f,
                            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                            exchange: &mut real_ex_f,
                            apply_permissions: &mut apply_f,
                        };
                        let note_f = guard_f
                            .restore_verified_backup(
                                &bak_f,
                                &del_bak_id,
                                Some(undo_f.clone()),
                                &mut ops_f,
                            )
                            .expect("failed restore must return a recovery note");
                        assert!(
                            note_f.contains("disappeared concurrently")
                                && note_f.contains("kept published --markdown-output")
                                && !note_f.contains("original --markdown-output preserved at"),
                            "backup deleted during undo put-back must not be reported preserved: {note_f}"
                        );

                        // Also cover `rollback_existing` deleting backup during undo put-back on
                        // quarantine failure.
                        let qdel_dir = notes_dir.join("rollback-existing-bak-del-in-putback");
                        std::fs::create_dir_all(&qdel_dir).unwrap();
                        let qdel_dest = qdel_dir.join("dest.md");
                        let qdel_bak = qdel_dir.join("bak");
                        std::fs::write(&qdel_dest, "pub-rb").unwrap();
                        std::fs::write(&qdel_bak, "orig-rb").unwrap();
                        let qdel_file = std::fs::File::open(&qdel_dest).unwrap();
                        let qdel_dest_id = super::any_inode_identity(&qdel_dest).unwrap();
                        let qdel_orig_id = super::any_inode_identity(&qdel_bak).unwrap();
                        let mut qdel_guard = super::PublishedBackup {
                            label: "--markdown-output".to_string(),
                            backup_description: "original",
                            final_path: qdel_dest.clone(),
                            backup: None,
                            published_identity: Some(super::PublishedIdentity::Unix {
                                file: qdel_file,
                                dev: qdel_dest_id.0,
                                ino: qdel_dest_id.1,
                                bytes: b"pub-rb".to_vec(),
                            }),
                        };
                        let qdel_parked = super::ParkedBackup {
                            path: qdel_bak.clone(),
                            identity: qdel_orig_id,
                        };
                        let mut fail_qbak = false;
                        let mut qdel_hook = |from: &std::path::Path, to: &std::path::Path| {
                            if from == qdel_bak.as_path() && !fail_qbak {
                                fail_qbak = true;
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    "injected quarantine EACCES",
                                ));
                            }
                            if to == qdel_dest.as_path() {
                                let _ = std::fs::remove_file(&qdel_bak);
                            }
                            super::rename_noreplace_path(from, to)
                        };
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        let mut qdel_ex = super::rename_exchange_path;
                        let mut qdel_apply = super::apply_staged_permissions;
                        let mut qdel_ops = super::PublishOps {
                            noreplace: &mut qdel_hook,
                            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                            exchange: &mut qdel_ex,
                            apply_permissions: &mut qdel_apply,
                        };
                        let qdel_note = qdel_guard
                            .rollback_existing(&qdel_parked, &[], &mut qdel_ops)
                            .expect("failed backup quarantine must return a recovery note");
                        assert!(
                            qdel_note.contains("disappeared concurrently")
                                && qdel_note.contains("kept published --markdown-output")
                                && !qdel_note.contains("original --markdown-output preserved at"),
                            "rollback_existing must inspect backup after put-back: {qdel_note}"
                        );
                    }

                    // (h) Post-publish verification failure in `publish_existing_entry` uses
                    // `describe_backup_state` so an intact backup is reported preserved and a
                    // missing backup is reported disappeared (never claiming a missing file is
                    // preserved).
                    {
                        let pub_chk_dir = notes_dir.join("publish-verify-fail-bak-check");
                        std::fs::create_dir_all(&pub_chk_dir).unwrap();
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        {
                            let dest_h = pub_chk_dir.join("report.md");
                            std::fs::write(&dest_h, "orig-h").unwrap();
                            let d_h = super::resolve_report_destination(
                                &dest_h,
                                "--markdown-output",
                                &pub_chk_dir,
                            )
                            .unwrap();
                            let forb_h = vec![d_h.path().to_path_buf()];
                            let mut st_h = vec![super::stage_one_report(
                                dest_h.as_path(),
                                "--markdown-output",
                                "pub-h",
                                d_h,
                                &forb_h,
                            )
                            .unwrap()];
                            let mut real_nr_h = super::rename_noreplace_path;
                            let mut hook_ex_h =
                                |left: &std::path::Path, right: &std::path::Path| {
                                    super::rename_exchange_path(left, right)?;
                                    // Keep `left` (the parked original) valid so
                                    // `validate_existing_file` succeeds, then replace `right` so
                                    // `matches_published_identity` fails.
                                    let other = pub_chk_dir.join("other-h.tmp");
                                    std::fs::write(&other, "other-h")?;
                                    std::fs::rename(&other, right)?;
                                    Ok(())
                                };
                            let mut apply_h = super::apply_staged_permissions;
                            let mut ops_h = super::PublishOps {
                                noreplace: &mut real_nr_h,
                                exchange: &mut hook_ex_h,
                                apply_permissions: &mut apply_h,
                            };
                            let err_h =
                                super::publish_staged_reports_with(&mut st_h, &forb_h, &mut ops_h)
                                    .expect_err("corrupted published destination must fail");
                            drop(st_h);
                            let msg_h = format!("{err_h:#}");
                            assert!(
                                msg_h.contains("original --markdown-output preserved at")
                                    && msg_h.contains("staging file changed concurrently"),
                                "publish verify failure with intact backup must report preserved: {msg_h}"
                            );
                        }

                        let missing_bak_h = pub_chk_dir.join("gone-bak");
                        let note_h_gone = guard_a.describe_backup_state(
                            &missing_bak_h,
                            &bak_a_id,
                            Some("staging file changed concurrently"),
                        );
                        assert!(
                            note_h_gone.contains("disappeared concurrently")
                                && note_h_gone.contains("staging file changed concurrently")
                                && !note_h_gone.contains("preserved at"),
                            "missing backup during publish verify failure must report disappearance: {note_h_gone}"
                        );
                    }

                    // (j) Missing staged file handle must fail BEFORE touching permissions on any
                    // file sitting at `tmp_path` (no pathname fallback).
                    {
                        let nohandle_dir = notes_dir.join("missing-handle-no-chmod");
                        std::fs::create_dir_all(&nohandle_dir).unwrap();
                        let dest_j = nohandle_dir.join("dest.md");
                        std::fs::write(&dest_j, "orig-j").unwrap();
                        std::fs::set_permissions(&dest_j, std::fs::Permissions::from_mode(0o644))
                            .unwrap();
                        let d_j = super::resolve_report_destination(
                            &dest_j,
                            "--markdown-output",
                            &nohandle_dir,
                        )
                        .unwrap();
                        let forb_j = vec![d_j.path().to_path_buf()];
                        let mut st_j = super::stage_one_report(
                            dest_j.as_path(),
                            "--markdown-output",
                            "pub-j",
                            d_j,
                            &forb_j,
                        )
                        .unwrap();
                        let repl_j = nohandle_dir.join("repl-j.tmp");
                        std::fs::write(&repl_j, "unrelated-j").unwrap();
                        std::fs::set_permissions(&repl_j, std::fs::Permissions::from_mode(0o600))
                            .unwrap();
                        let tmp_j_path = match &mut st_j.target {
                            super::StagedTarget::Temp {
                                tmp_path,
                                staged_file,
                                ..
                            } => {
                                *staged_file = None;
                                std::fs::rename(&repl_j, tmp_path.as_path()).unwrap();
                                tmp_path.clone()
                            }
                            super::StagedTarget::Direct(_) => unreachable!(),
                        };
                        let mut apply_j = super::apply_staged_permissions;
                        let err_j = super::prepare_existing_publish(&mut st_j, &mut apply_j)
                            .expect_err("missing staged handle must fail closed");
                        assert!(
                            err_j
                                .to_string()
                                .contains("missing staged temp file handle"),
                            "unexpected error: {err_j:#}"
                        );
                        assert_eq!(
                            std::fs::metadata(&tmp_j_path).unwrap().permissions().mode() & 0o777,
                            0o600,
                            "replacement permissions must remain untouched when handle is missing"
                        );
                        drop(st_j);
                    }

                    // (g) `commit` must verify backup identity inside its private slot and refuse
                    // to delete an unrelated replacement installed during quarantine.
                    {
                        let commit_dir = notes_dir.join("commit-slot-reverify");
                        std::fs::create_dir_all(&commit_dir).unwrap();
                        let bak_g = commit_dir.join("bak-g");
                        std::fs::write(&bak_g, "orig-g").unwrap();
                        let commit_bak_id = super::any_inode_identity(&bak_g).unwrap();
                        let guard_g = super::PublishedBackup {
                            label: "--markdown-output".to_string(),
                            backup_description: "original",
                            final_path: commit_dir.join("dest-g.md"),
                            backup: Some(super::ParkedBackup {
                                path: bak_g.clone(),
                                identity: commit_bak_id,
                            }),
                            published_identity: None,
                        };
                        let mut replaced_in_commit = false;
                        let mut hook_g = |from: &std::path::Path, to: &std::path::Path| {
                            if from == bak_g.as_path() && !replaced_in_commit {
                                replaced_in_commit = true;
                                let repl = commit_dir.join("repl-g.tmp");
                                std::fs::write(&repl, "unrelated-commit").unwrap();
                                std::fs::rename(&repl, from).unwrap();
                            }
                            super::rename_noreplace_path(from, to)
                        };
                        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                        let mut real_ex_g = super::rename_exchange_path;
                        let mut apply_g = super::apply_staged_permissions;
                        let mut ops_g = super::PublishOps {
                            noreplace: &mut hook_g,
                            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
                            exchange: &mut real_ex_g,
                            apply_permissions: &mut apply_g,
                        };
                        guard_g.commit(&[], &mut ops_g);
                        assert_eq!(
                            std::fs::read_to_string(&bak_g).unwrap(),
                            "unrelated-commit",
                            "commit must put back and preserve an unrelated replacement"
                        );
                    }
                }
            }
        }

        // 6. Non-vacuous internal staging/backup filename collision tests:
        // (a) new Markdown output matching the next sibling's staging filename,
        // (b) existing Markdown + new JSON output matching the backup filename,
        // (c) new JSON output whose parent directory matches the first staging filename.
        {
            let pid = std::process::id();

            let case_a = root.join("collision-tmp");
            std::fs::create_dir_all(&case_a).unwrap();
            let seq_a = super::REPORT_TMP_SEQ.load(std::sync::atomic::Ordering::Relaxed);
            let md_a = case_a.join(format!(".gnr8-report-tmp-{pid}-{}", seq_a + 1));
            let js_a = case_a.join("out.json");
            super::write_report_files(
                &[
                    (md_a.as_path(), "--markdown-output", "md-a"),
                    (js_a.as_path(), "--json-output", "js-a"),
                ],
                &case_a,
            )
            .expect("new output matching sibling tmp name must not collide");
            assert_eq!(std::fs::read_to_string(&md_a).unwrap(), "md-a");
            assert_eq!(std::fs::read_to_string(&js_a).unwrap(), "js-a");

            let case_b = root.join("collision-bak");
            std::fs::create_dir_all(&case_b).unwrap();
            let seq_b = super::REPORT_TMP_SEQ.load(std::sync::atomic::Ordering::Relaxed);
            let md_b = case_b.join("a.md");
            std::fs::write(&md_b, "old-md-b").unwrap();
            let predicted_bak = case_b.join(format!(".gnr8-report-bak-{pid}-{seq_b}"));
            let mut real_noreplace = super::rename_noreplace_path;
            let quarantined = super::move_to_private_slot(
                &md_b,
                "--markdown-output",
                std::slice::from_ref(&predicted_bak),
                &mut real_noreplace,
            )
            .expect("quarantine slot allocation must skip forbidden backup name")
            .expect("existing file must move into a private slot");
            assert_ne!(
                quarantined, predicted_bak,
                "quarantine slot must skip forbidden path"
            );
            assert!(!predicted_bak.exists());
            assert_eq!(std::fs::read_to_string(&quarantined).unwrap(), "old-md-b");
            let _ = std::fs::remove_file(&quarantined);

            let case_c = root.join("collision-parent");
            std::fs::create_dir_all(&case_c).unwrap();
            let seq_c = super::REPORT_TMP_SEQ.load(std::sync::atomic::Ordering::Relaxed);
            let md_c = case_c.join("r.md");
            let js_c = case_c
                .join(format!(".gnr8-report-tmp-{pid}-{seq_c}"))
                .join("r.json");
            super::write_report_files(
                &[
                    (md_c.as_path(), "--markdown-output", "md-c"),
                    (js_c.as_path(), "--json-output", "js-c"),
                ],
                &case_c,
            )
            .expect("output parent directory matching staging name must not be blocked");
            assert_eq!(std::fs::read_to_string(&md_c).unwrap(), "md-c");
            assert_eq!(std::fs::read_to_string(&js_c).unwrap(), "js-c");
        }

        assert!(
            std::fs::read_dir(&root)
                .unwrap()
                .filter_map(Result::ok)
                .all(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with(".gnr8-report-tmp-") && !name.starts_with(".gnr8-report-bak-")
                }),
            "no leftover temp or backup files may remain"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// Independent Unix test covering FIFO special destinations so it executes on Linux, macOS,
    /// and FreeBSD without depending on atomic-exchange support.
    #[cfg(unix)]
    #[test]
    fn direct_fifo_destinations_reject_concurrent_replacement_without_blocking() {
        use std::process::Command;

        let root = std::env::temp_dir().join(format!(
            "gnr8-direct-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        // 1. Replacing a resolved FIFO with a regular file fails closed without modifying it.
        let fifo_path = root.join("report.fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap()
            .success());
        let resolved = super::resolve_report_destination(&fifo_path, "--json-output", &root)
            .expect("FIFO must resolve as a direct special destination");
        let stream = resolved
            .stream()
            .expect("expected Direct destination for FIFO");
        let replacement = root.join("regular-repl.tmp");
        std::fs::write(&replacement, "concurrent").unwrap();
        std::fs::rename(&replacement, &fifo_path).unwrap();
        let err = super::write_direct_report(
            resolved.path(),
            stream,
            "--json-output",
            "{\"appended\":true}\n",
        )
        .expect_err("FIFO replaced by regular file must be rejected before write");
        assert!(
            err.to_string()
                .contains("changed from a special file to a regular file"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&fifo_path).unwrap(),
            "concurrent",
            "replacement regular file must not be modified"
        );

        // 2. Replacing a resolved FIFO with another unread FIFO fails immediately without hanging.
        let fifo_a = root.join("fifo-a");
        let fifo_b = root.join("fifo-b");
        assert!(Command::new("mkfifo")
            .arg(&fifo_a)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("mkfifo")
            .arg(&fifo_b)
            .status()
            .unwrap()
            .success());
        let res_a = super::resolve_report_destination(&fifo_a, "--json-output", &root)
            .expect("fifo_a must resolve");
        let stream_a = res_a.stream().expect("expected Direct stream for fifo_a");
        std::fs::rename(&fifo_b, &fifo_a).unwrap();
        let swap_err = super::write_direct_report(res_a.path(), stream_a, "--json-output", "{}\n")
            .expect_err("FIFO swapped for another unread FIFO must fail immediately");
        assert!(
            swap_err.to_string().contains("was replaced concurrently"),
            "unexpected error: {swap_err:#}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// Independent Unix test covering `/dev/fd/N` destinations: genuine regular-file append,
    /// concurrent swap to an unrelated regular file, and concurrent swap to an unread FIFO.
    #[cfg(unix)]
    #[test]
    fn direct_fd_alias_destinations_verify_identity_without_blocking() {
        use std::os::fd::AsRawFd;
        use std::process::Command;

        let root = std::env::temp_dir().join(format!(
            "gnr8-direct-fd-alias-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let alias_backing = root.join("alias-backing.log");
        std::fs::write(&alias_backing, "prior\n").unwrap();
        let backing_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&alias_backing)
            .unwrap();
        let dev_fd_target = PathBuf::from(format!("/dev/fd/{}", backing_file.as_raw_fd()));
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        if !dev_fd_target.exists() {
            // FreeBSD stock devfs exposes only `/dev/fd/0..2` unless `fdescfs` is mounted.
            drop(backing_file);
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let alias_link = root.join("fd-alias-link");
        std::os::unix::fs::symlink(&dev_fd_target, &alias_link).unwrap();
        let res_alias = super::resolve_report_destination(&alias_link, "--markdown-output", &root)
            .expect("/dev/fd/N symlink must resolve as FdAliasAppend");
        let stream_alias = res_alias
            .stream()
            .expect("expected Direct stream for /dev/fd/N");
        super::write_direct_report(
            res_alias.path(),
            stream_alias,
            "--markdown-output",
            "ok-via-dev-fd\n",
        )
        .expect("/dev/fd/N append regular-file write must succeed");
        assert_eq!(
            std::fs::read_to_string(&alias_backing).unwrap(),
            "prior\nok-via-dev-fd\n"
        );

        let unrelated_file = root.join("unrelated-file.log");
        std::fs::write(&unrelated_file, "keep-me").unwrap();
        let swap_tmp = root.join("swap-regular.tmp");
        std::os::unix::fs::symlink(&unrelated_file, &swap_tmp).unwrap();
        std::fs::rename(&swap_tmp, &alias_link).unwrap();
        let reg_swap_err = super::write_direct_report(
            res_alias.path(),
            stream_alias,
            "--markdown-output",
            "must-not-append\n",
        )
        .expect_err("fd alias replaced by unrelated regular file must fail post-open check");
        assert!(
            reg_swap_err
                .to_string()
                .contains("was replaced concurrently"),
            "unexpected error: {reg_swap_err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&unrelated_file).unwrap(),
            "keep-me",
            "unrelated regular file must remain unmodified"
        );

        let unread_fifo = root.join("unread.fifo");
        assert!(Command::new("mkfifo")
            .arg(&unread_fifo)
            .status()
            .unwrap()
            .success());
        std::fs::rename(&unread_fifo, &alias_link).unwrap();
        let nonblock_err = super::write_direct_report(
            res_alias.path(),
            stream_alias,
            "--markdown-output",
            "must-not-hang\n",
        )
        .expect_err("fd alias replaced by unread FIFO must fail without hanging");
        assert!(
            nonblock_err
                .to_string()
                .contains("was replaced concurrently"),
            "unexpected error: {nonblock_err:#}"
        );
        drop(backing_file);

        let _ = std::fs::remove_dir_all(root);
    }

    /// Pins that non-Linux Unix regular-file `/dev/fd/N` protection rejects descriptors opened
    /// without `O_APPEND` (preventing prefix overwrites when the kernel duplicates the caller's
    /// open file description) and accepts `O_APPEND` descriptors.
    #[cfg(unix)]
    #[test]
    fn direct_fd_alias_append_mode_guard_rejects_non_append_regular_descriptor() {
        let root = temp_root("direct-fd-alias-append-guard");
        std::fs::create_dir_all(&root).unwrap();
        let log_path = root.join("existing.log");
        std::fs::write(&log_path, "prior-bytes\n").unwrap();

        let non_append = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&log_path)
            .unwrap();
        let err = super::ensure_fd_alias_append_mode(&non_append, &log_path, "--markdown-output")
            .expect_err("non-append regular descriptor must be rejected");
        assert!(
            err.to_string()
                .contains("non-append regular-file descriptor"),
            "unexpected error: {err:#}"
        );
        #[cfg(not(target_os = "linux"))]
        {
            use std::os::fd::AsRawFd;
            let dev_fd = PathBuf::from(format!("/dev/fd/{}", non_append.as_raw_fd()));
            if cfg!(target_vendor = "apple") || dev_fd.exists() {
                let res = super::resolve_report_destination(&dev_fd, "--markdown-output", &root)
                    .expect("/dev/fd/N must resolve");
                let stream = res.stream().expect("expected Direct stream");
                let write_err = super::write_direct_report(
                    res.path(),
                    stream,
                    "--markdown-output",
                    "clobber\n",
                )
                .expect_err("non-append /dev/fd/N regular write must fail on non-Linux Unix");
                assert!(
                    write_err
                        .to_string()
                        .contains("non-append regular-file descriptor"),
                    "unexpected error: {write_err:#}"
                );
            }
        }
        drop(non_append);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "prior-bytes\n",
            "existing bytes must remain untouched"
        );

        let append_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap();
        super::ensure_fd_alias_append_mode(&append_file, &log_path, "--markdown-output")
            .expect("append regular descriptor must be accepted");
        drop(append_file);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Independent Unix test covering large delayed-reader pipe writes via `/dev/fd/N` and
    /// genuine `ENXIO` on an unreplaced Unix domain socket.
    #[cfg(unix)]
    #[test]
    fn direct_report_destinations_pipe_and_unix_socket() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};

        struct RemoveDirOnDrop(PathBuf);
        impl Drop for RemoveDirOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = temp_root("direct-pipe-sock");
        let _root_guard = RemoveDirOnDrop(root.clone());

        // 1. `/dev/fd/N` backed by a pipe writes a payload larger than the OS pipe buffer (256 KiB)
        // with a delayed reader without hitting `EAGAIN` (pins restoring blocking mode). Redirect
        // child stdout to a temp file so the child never blocks on an unread stdout pipe.
        let pipe_out_path = root.join("pipe-out.txt");
        let pipe_out_file = std::fs::File::create(&pipe_out_path).unwrap();
        let mut pipe_sink = Command::new("sh")
            .args(["-c", "sleep 0.05; cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(pipe_out_file))
            .spawn()
            .expect("spawn delayed pipe reader");
        let pipe_in = pipe_sink.stdin.take().expect("piped stdin");
        let pipe_fd_path = PathBuf::from(format!("/dev/fd/{}", pipe_in.as_raw_fd()));
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        let check_pipe_fd = true;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let check_pipe_fd = pipe_fd_path.exists();
        if check_pipe_fd {
            let pipe_res = super::resolve_report_destination(&pipe_fd_path, "--json-output", &root)
                .expect("/dev/fd/N pipe must resolve");
            let pipe_stream = pipe_res.stream().expect("expected Direct stream");
            let large_payload = "x".repeat(256 * 1024);
            super::write_direct_report(
                pipe_res.path(),
                pipe_stream,
                "--json-output",
                &large_payload,
            )
            .expect("large /dev/fd/N pipe write must not fail with EAGAIN");
            drop(pipe_in);
            let status = pipe_sink.wait().unwrap();
            assert!(status.success());
            assert_eq!(
                std::fs::metadata(&pipe_out_path).unwrap().len(),
                large_payload.len() as u64
            );
        } else {
            drop(pipe_in);
            let _ = pipe_sink.wait();
        }

        // 2. An unreplaced Unix domain socket surfaces the genuine OS `ENXIO` open error rather
        // than falsely claiming concurrent replacement. Allocate the short directory exclusively
        // (never adopting a pre-existing directory) so cleanup cannot delete unrelated files and
        // `sun_path` stays well under Apple/FreeBSD's 104-byte limit.
        let sock_base = if std::env::temp_dir().as_os_str().len() <= 80 {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let sock_dir = (0..64)
            .find_map(|_| {
                let seq = super::REPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let cand = sock_base.join(format!("g8s-{:x}-{seq}", std::process::id() & 0xffff));
                match std::fs::create_dir(&cand) {
                    Ok(()) => Some(cand),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => None,
                    other => {
                        other.expect("create exclusive socket dir");
                        None
                    }
                }
            })
            .expect("allocate exclusive short socket directory");
        let _sock_guard = RemoveDirOnDrop(sock_dir.clone());
        let sock_path = sock_dir.join("s");
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        let sock_res = super::resolve_report_destination(&sock_path, "--json-output", &sock_dir)
            .expect("unix socket resolves as SpecialAppend");
        let sock_stream = sock_res.stream().expect("expected Direct stream");
        let sock_err =
            super::write_direct_report(sock_res.path(), sock_stream, "--json-output", "{}\n")
                .expect_err("opening a unix socket for append must fail with ENXIO");
        let sock_msg = format!("{sock_err:#}");
        assert!(
            sock_msg.contains("failed to open") && !sock_msg.contains("was replaced concurrently"),
            "unreplaced unix socket must surface OS ENXIO, not replacement: {sock_msg}"
        );
        drop(listener);
    }

    /// Explicit `DirectStream::Stdout` / `Stderr` cross-stream collision detection uses captured
    /// stdio metadata directly rather than pathname `stat` (preventing virtual devfs `st_dev`
    /// mismatches on macOS/FreeBSD from hiding a shared regular file).
    #[cfg(unix)]
    #[test]
    fn direct_stdio_collision_uses_captured_descriptor_metadata() {
        use std::path::Path;

        let root = temp_root("direct-stdio-devfs-collision");
        std::fs::create_dir_all(&root).unwrap();
        let shared_log = root.join("shared.log");
        std::fs::write(&shared_log, "prior\n").unwrap();
        let shared_meta = std::fs::metadata(&shared_log).unwrap();
        let virtual_stdout = super::ResolvedDestination::Direct {
            path: root.join("nonexistent-devfs-stdout"),
            stream: super::DirectStream::Stdout,
        };
        let virtual_stderr = super::ResolvedDestination::Direct {
            path: root.join("nonexistent-devfs-stderr"),
            stream: super::DirectStream::Stderr,
        };
        let err_out = super::check_distinct_from_stdio_with(
            Path::new("/dev/stdout"),
            "--markdown-output",
            &virtual_stdout,
            Some(&shared_meta),
            Some(&shared_meta),
        )
        .expect_err("/dev/stdout must detect shared stdout/stderr regular file without path stat");
        assert!(
            err_out
                .to_string()
                .contains("same regular file as both stdout and stderr"),
            "{err_out:#}"
        );
        let err_err = super::check_distinct_from_stdio_with(
            Path::new("/dev/stderr"),
            "--json-output",
            &virtual_stderr,
            Some(&shared_meta),
            Some(&shared_meta),
        )
        .expect_err("/dev/stderr must detect shared stdout/stderr regular file without path stat");
        assert!(
            err_err
                .to_string()
                .contains("same regular file as both stdout and stderr"),
            "{err_err:#}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Pins that an unchanged named FIFO accessed via `/dev/fd/N` whose reader disconnected
    /// surfaces the genuine OS `ENXIO` error rather than claiming concurrent replacement.
    #[cfg(target_os = "linux")]
    #[test]
    fn direct_unchanged_fifo_fd_alias_surfaces_os_enxio() {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        use std::os::fd::AsRawFd;
        use std::process::Command;

        let root = temp_root("direct-unchanged-fifo-enxio");
        std::fs::create_dir_all(&root).unwrap();
        let fifo = root.join("unchanged.fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let reader = openat(
            CWD,
            &fifo,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open FIFO reader non-blocking");
        let writer = openat(CWD, &fifo, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())
            .expect("open FIFO writer while reader is attached");
        drop(reader);
        // Wait until any sibling test thread's concurrently forked child completes `exec` (closing
        // its inherited `CLOEXEC` copy of `reader`) so the FIFO genuinely has zero readers.
        let mut reader_gone = false;
        for _ in 0..200 {
            match openat(
                CWD,
                &fifo,
                OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Err(rustix::io::Errno::NXIO) => {
                    reader_gone = true;
                    break;
                }
                Ok(probe_fd) => {
                    drop(probe_fd);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                other => {
                    other.expect("probe FIFO reader closure");
                }
            }
        }
        assert!(reader_gone, "FIFO reader handle did not close within 1s");

        let dev_fd = PathBuf::from(format!("/dev/fd/{}", writer.as_raw_fd()));
        let res = super::resolve_report_destination(&dev_fd, "--json-output", &root)
            .expect("/dev/fd/N backed by unchanged FIFO must resolve");
        let stream = res.stream().expect("expected Direct stream");
        let err = super::write_direct_report(res.path(), stream, "--json-output", "{}\n")
            .expect_err("re-opening unchanged FIFO without a reader must fail with ENXIO");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to open") && !msg.contains("was replaced concurrently"),
            "unchanged FIFO fd alias must surface OS ENXIO, not replacement: {msg}"
        );
        drop(writer);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Pins that `SpecialAppend` (`require_non_regular = true, allow_fifo_block = false`, e.g. a
    /// PTY slave character device) restores blocking mode on Unix before writing so a large
    /// payload against a delayed reader does not fail mid-report with `EAGAIN`.
    #[cfg(unix)]
    #[test]
    fn direct_special_append_restores_blocking_mode_for_large_pty_write() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let root = temp_root("direct-special-pty-blocking");
        std::fs::create_dir_all(&root).unwrap();
        let count_path = root.join("pty-bytes.txt");
        let payload_len = 128 * 1024usize;
        let py = r"
import os, pty, select, sys, termios, time
target = int(sys.argv[1])
out_path = sys.argv[2]
try:
    m, s = pty.openpty()
except OSError:
    sys.stdout.write('NO_PTY\n')
    sys.stdout.flush()
    sys.exit(0)
attrs = termios.tcgetattr(s)
attrs[0] = 0
attrs[1] = 0
attrs[3] = 0
termios.tcsetattr(s, termios.TCSANOW, attrs)
sys.stdout.write(os.ttyname(s) + '\n')
sys.stdout.flush()
time.sleep(0.05)
total = 0
deadline = time.monotonic() + 10.0
while total < target and time.monotonic() < deadline:
    r, _, _ = select.select([m], [], [], max(0.0, deadline - time.monotonic()))
    if not r:
        break
    chunk = os.read(m, 65536)
    if not chunk:
        break
    total += len(chunk)
with open(out_path, 'w') as fh:
    fh.write(str(total))
os.close(s)
os.close(m)
";
        let spawn_res = Command::new("python3")
            .args(["-c", py, &payload_len.to_string()])
            .arg(&count_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        if spawn_res
            .as_ref()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        {
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let mut child = spawn_res.expect("spawn python3 PTY helper");
        let mut line = String::new();
        {
            let stdout = child.stdout.take().expect("piped stdout");
            std::io::BufReader::new(stdout)
                .read_line(&mut line)
                .expect("read PTY slave path");
        }
        let slave = line.trim();
        if slave == "NO_PTY" {
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let slave_path = PathBuf::from(slave);
        let res = super::resolve_report_destination(&slave_path, "--json-output", &root)
            .expect("PTY slave must resolve as SpecialAppend");
        let stream = res.stream().expect("expected Direct stream for PTY slave");
        let payload = "p".repeat(payload_len);
        let write_res = super::write_direct_report(res.path(), stream, "--json-output", &payload);
        if write_res.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().expect("wait for python3 PTY helper");
        write_res.expect("large SpecialAppend PTY write must not fail with EAGAIN");
        assert!(status.success(), "python3 PTY helper exited with {status}");
        let recorded: usize = std::fs::read_to_string(&count_path)
            .expect("read recorded PTY byte count")
            .trim()
            .parse()
            .expect("parse recorded PTY byte count");
        assert_eq!(recorded, payload_len);
        let _ = std::fs::remove_dir_all(root);
    }

    /// On platforms without an atomic no-replace rename primitive (e.g. FreeBSD), staging failures
    /// and unsupported publication errors must both leave existing report files untouched.
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
    #[test]
    fn write_report_files_reports_unsupported_without_modifying_existing_files() {
        let root = temp_root("changes-output-unsupported");
        std::fs::create_dir_all(&root).unwrap();

        let existing_md = root.join("existing.md");
        std::fs::write(&existing_md, "previous markdown").unwrap();
        let dir_as_json = root.join("json-dir");
        std::fs::create_dir_all(&dir_as_json).unwrap();
        let stage_err = super::write_report_files(
            &[
                (existing_md.as_path(), "--markdown-output", "new markdown"),
                (dir_as_json.as_path(), "--json-output", "{}"),
            ],
            &root,
        )
        .expect_err("directory destination must fail before publishing sibling report");
        assert!(
            stage_err.to_string().contains("is a directory"),
            "{stage_err}"
        );
        assert_eq!(
            std::fs::read_to_string(&existing_md).unwrap(),
            "previous markdown"
        );

        let err = super::write_report_files(
            &[(existing_md.as_path(), "--markdown-output", "new markdown")],
            &root,
        )
        .expect_err("regular-file publication must report Unsupported on this platform");
        assert!(
            format!("{err:#}").contains("atomic no-replace rename is not supported"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&existing_md).unwrap(),
            "previous markdown"
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
