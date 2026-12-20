//! The machine-global content-addressed store: one place on a machine for work already done.
//!
//! A project keeps its own cache under `.gnr8/cache`, and that cache is per checkout. Every git
//! worktree of one repository therefore recompiles the same worker from the same bytes and
//! re-extracts the same source tree, and a machine with a dozen worktrees pays for the same answer
//! a dozen times. The store is where those answers are shared.
//!
//! ## What makes sharing legitimate
//!
//! Nothing here decides a fact. Every entry is written under a key that already names the complete
//! input surface of the derivation that produced it — the worker's build fingerprint, the source
//! analysis's cache key — and every entry records that key INSIDE itself, so an entry can only ever
//! be offered as the answer to the exact question it answered. That is what makes a shared hit
//! provably equal to recomputing locally: same key ⇒ same inputs ⇒ same output, which is the
//! determinism invariant the whole product already rests on.
//!
//! That obligation is the caller's, and it is the only one this module asks for: a derivation whose
//! key does NOT name everything it read — a `.gnr8/` crate compiling a directory its fingerprint
//! never hashes — never reaches the store at all, because there one key would cover two different
//! answers. It is recomputed locally instead, which is slower and never wrong.
//!
//! So the store is a memo, not a second derivation path. There is still exactly one way to build a
//! worker and exactly one way to extract a graph; the store only lets a machine skip repeating one.
//! An entry that cannot prove it belongs to this question is deleted, not interpreted.
//!
//! ## Trust
//!
//! The store is **one user's state on one machine**, at the trust level of `~/.cargo/registry` or
//! the per-user `$TMPDIR/gnr8-goextract-<uid>` (`$TMPDIR/gnr8-goextract` on Windows) fallback
//! directory used when sharing is off. gnr8 creates
//! it private to the invoking user (`0700` on Unix) and never shares it between users, over a
//! network, or with a remote. Every restore re-hashes the bytes it copied before anything runs them.
//!
//! Content verification catches corruption — a truncated copy, a half-written file, a bad disk. It
//! cannot make a directory that OTHER users can write into safe, because whoever can rewrite an
//! entry can rewrite the hash beside it. Point [`GNR8_CACHE_STORE_ENV`] at local storage only you
//! can write, exactly as you would a cargo registry — not at a share several machines mount. A
//! worker binary is a native executable, and while the build fingerprint covers the host `gnr8`
//! executable's own content — so a different platform's gnr8 can never match one of these keys — it
//! says nothing about the system libraries the machine that built it linked against.
//!
//! ## Failure is a miss, never an error
//!
//! No read, write, or path resolution here can fail a run. A store that does not exist, cannot be
//! created, is full, or holds a corrupt entry is a *miss*: the caller derives the fact the one way it
//! always could. Deleting the whole directory is always safe.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

static STORE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Abandoned store temporary files older than this age are reclaimed during namespace pruning.
const ABANDONED_TMP_AGE: Duration = Duration::from_secs(3600);

/// Overrides where the store lives, or turns sharing off.
///
/// An absolute path names the store directory. `off`, `disabled`, or `none` (any casing) turns
/// sharing off, leaving each project with only its own `.gnr8/cache`. Unset means the platform's
/// user cache directory. Any other value — a relative path, an empty string — is not a location
/// gnr8 can resolve, so sharing is off for that run.
pub const GNR8_CACHE_STORE_ENV: &str = "GNR8_CACHE_STORE";

/// The directory gnr8 keeps under the platform cache directory.
const CACHE_DIR_NAME: &str = "gnr8";

/// The store's directory inside gnr8's cache directory.
const STORE_DIR_NAME: &str = "store";

/// The values of [`GNR8_CACHE_STORE_ENV`] that turn sharing off.
const OFF_VALUES: [&str; 3] = ["off", "disabled", "none"];

/// The longest key the store will build a path from.
///
/// Every key gnr8 writes is a blake3 hex digest, which is 64. The bound exists so that a key is a
/// file name and can never become anything else.
const MAX_KEY_LEN: usize = 128;

/// Which kind of answer an entry records.
///
/// A namespace is a fixed directory name chosen here, never a caller-supplied string, so the
/// store's layout stays the store's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    /// Built `.gnr8/` worker binaries, keyed by the build fingerprint.
    Worker,
    /// Go source-analysis graphs, keyed by the source cache key.
    GoGinSource,
    /// `gofmt` answers for one emitted source set, keyed by the formatter and that set.
    GofmtMemo,
    /// Built-in target emission memos, keyed by host, declarations, formatter, and projected graph.
    EmissionMemo,
}

impl Namespace {
    /// Relative directory segments under a store root for this namespace.
    const fn segments(self) -> &'static [&'static str] {
        match self {
            Self::Worker => &["worker"],
            Self::GoGinSource => &["sources", "go-gin"],
            Self::GofmtMemo => &["gofmt"],
            Self::EmissionMemo => &["emission"],
        }
    }

    #[cfg(test)]
    fn dir(self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        for segment in self.segments() {
            path.push(segment);
        }
        path
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Worker | Self::GoGinSource | Self::GofmtMemo => "json",
            Self::EmissionMemo => "memo",
        }
    }

    fn entry_file_name(self, key: &str) -> String {
        format!("{key}.{}", self.extension())
    }
}

/// A machine-global content-addressed store rooted at one directory.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// The store this environment asks for, or `None` when sharing is off or has no location.
    ///
    /// This is the one place gnr8 reads [`GNR8_CACHE_STORE_ENV`]. Everything below it takes the
    /// resolved store as an argument, so a library call can never depend on the ambient environment
    /// and a test can never reach the developer's own store by accident.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let root = resolve_root(
            std::env::var(GNR8_CACHE_STORE_ENV).ok().as_deref(),
            std::env::var("XDG_CACHE_HOME").ok().as_deref(),
            std::env::var("LOCALAPPDATA").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )?;
        Some(Self::at(root))
    }

    /// A store rooted at an explicit directory.
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The store's root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The bytes recorded for `key`, or `None` when nothing is recorded or the path traverses a
    /// symlink or non-regular file.
    #[must_use]
    pub fn read(&self, namespace: Namespace, key: &str) -> Option<Vec<u8>> {
        let shard_str = shard(key)?;
        let root_dir = self.open_root_dir()?;
        let ns_dir = open_dir_nofollow_path(&root_dir, namespace.segments())?;
        let shard_dir = ns_dir.open_dir_nofollow(&shard_str).ok()?;
        let entry_name = namespace.entry_file_name(key);
        let mut file = open_readonly_nofollow_nonblock(&shard_dir, &entry_name).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    /// The bytes recorded for `key`, or `None` when absent, non-regular, symlinked, or larger than
    /// `max_bytes`.
    ///
    /// Opens namespace, shard, and entry through capability-relative no-follow handles (with
    /// `O_NOFOLLOW | O_NONBLOCK` on Unix so a concurrent swap to a symlink or FIFO never redirects
    /// or blocks) and reads through `Read::take(max_bytes + 1)` so an oversized or growing file
    /// cannot exhaust memory.
    #[must_use]
    pub fn read_bounded(&self, namespace: Namespace, key: &str, max_bytes: u64) -> Option<Vec<u8>> {
        let shard_str = shard(key)?;
        let root_dir = self.open_root_dir()?;
        let ns_dir = open_dir_nofollow_path(&root_dir, namespace.segments())?;
        let shard_dir = ns_dir.open_dir_nofollow(&shard_str).ok()?;
        let entry_name = namespace.entry_file_name(key);
        read_bounded_in_dir(&shard_dir, &entry_name, max_bytes)
    }

    /// Record `bytes` for `key`, doing nothing at all if that is not possible.
    pub fn publish(&self, namespace: Namespace, key: &str, bytes: &[u8]) {
        let Some(shard_str) = shard(key) else {
            return;
        };
        let Ok(root_dir) = self.ensure_root_dir() else {
            return;
        };
        let Ok(ns_dir) = create_dir_nofollow_path(&root_dir, namespace.segments(), true) else {
            return;
        };
        let Ok(shard_dir) = create_dir_nofollow_path(&ns_dir, &[shard_str.as_str()], true) else {
            return;
        };
        let entry_name = namespace.entry_file_name(key);
        let _ = write_atomically_in_dir(&shard_dir, &entry_name, bytes);
    }

    /// Record `bytes` for `key` when within both `max_entry_bytes` and `max_total_bytes`, then
    /// prune oldest sibling entries in `namespace` if entry count exceeds `max_entries` or total
    /// size exceeds `max_total_bytes`.
    pub fn publish_bounded(
        &self,
        namespace: Namespace,
        key: &str,
        bytes: &[u8],
        max_entry_bytes: u64,
        max_entries: usize,
        max_total_bytes: u64,
    ) {
        let effective_max = max_entry_bytes.min(max_total_bytes);
        if max_entries == 0 || !u64::try_from(bytes.len()).is_ok_and(|len| len <= effective_max) {
            return;
        }
        let Some(shard_str) = shard(key) else {
            return;
        };
        let Ok(root_dir) = self.ensure_root_dir() else {
            return;
        };
        let Ok(ns_dir) = create_dir_nofollow_path(&root_dir, namespace.segments(), true) else {
            return;
        };
        let Ok(shard_dir) = create_dir_nofollow_path(&ns_dir, &[shard_str.as_str()], true) else {
            return;
        };
        let entry_name = namespace.entry_file_name(key);
        if write_atomically_in_dir(&shard_dir, &entry_name, bytes).is_err() {
            return;
        }
        prune_namespace(
            &ns_dir,
            namespace,
            &shard_str,
            &entry_name,
            max_entries,
            max_total_bytes,
        );
    }

    /// Delete the entry for `key`, which a caller does when it proved the entry is not usable.
    pub fn discard(&self, namespace: Namespace, key: &str) {
        let Some(shard_str) = shard(key) else {
            return;
        };
        let Some(root_dir) = self.open_root_dir() else {
            return;
        };
        let Some(ns_dir) = open_dir_nofollow_path(&root_dir, namespace.segments()) else {
            return;
        };
        let Ok(shard_dir) = ns_dir.open_dir_nofollow(&shard_str) else {
            return;
        };
        let entry_name = namespace.entry_file_name(key);
        let _ = shard_dir.remove_file(&entry_name);
    }

    /// Where the blob whose blake3 hex digest is `hash` lives.
    ///
    /// A blob is named by its own content, so two publishers of different bytes never write the same
    /// file and a published blob is never rewritten in place.
    #[must_use]
    pub fn blob_path(&self, hash: &str) -> Option<PathBuf> {
        Some(self.root.join("blobs").join(shard(hash)?).join(hash))
    }

    /// Copy `source` into the store under its content hash, doing nothing if that is not possible.
    ///
    /// The caller has already hashed `source` — that hash is what the entry pointing at this blob
    /// records — so the store takes it rather than reading the file a second time.
    ///
    /// A blob that is already there is left alone: it is named by its own content, so re-copying it
    /// could only produce the same bytes. If it has since been corrupted, the restore that reads it
    /// removes it, and the publish after that build writes it again.
    pub fn publish_blob(&self, hash: &str, source: &Path) {
        let Some(shard_str) = shard(hash) else {
            return;
        };
        let Ok(root_dir) = self.ensure_root_dir() else {
            return;
        };
        let Ok(shard_dir) =
            create_dir_nofollow_path(&root_dir, &["blobs", shard_str.as_str()], true)
        else {
            return;
        };
        if shard_dir
            .symlink_metadata(hash)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
        {
            return;
        }
        let Ok(mut src) = std::fs::File::open(source) else {
            return;
        };
        let Ok(src_permissions) = src.metadata().map(|meta| meta.permissions()) else {
            return;
        };
        let Ok((temporary, mut dst)) = create_unique_temporary_in_dir(&shard_dir, hash) else {
            return;
        };
        let write_ok = std::io::copy(&mut src, &mut dst).is_ok()
            && dst.flush().is_ok()
            && dst.set_permissions(src_permissions).is_ok();
        drop(dst);
        if !write_ok || shard_dir.rename(&temporary, &shard_dir, hash).is_err() {
            let _ = shard_dir.remove_file(&temporary);
        }
    }

    /// Private directory under this store for compiled sidecar helper binaries (e.g. `goextract`),
    /// returning `None` if `helper` or `key` is invalid or if any path segment traverses a symlink,
    /// has untrusted ownership/permissions, or cannot be opened/created safely.
    #[must_use]
    pub(crate) fn open_helper_dir(&self, helper: &str, key: &str) -> Option<(PathBuf, Dir)> {
        if !is_valid_helper_name(helper) {
            return None;
        }
        let shard_str = shard(key)?;
        let root_dir = self.ensure_root_dir().ok()?;
        // The store root itself may be pre-created by the user under a normal umask (e.g. 0775 on
        // UPG hosts), so reject foreign ownership and world-writability on the root, then enforce
        // strict owner-only non-group/world-writable trust (`mode & 0o022 == 0`) on every segment
        // gnr8 owns beneath it.
        verify_dir_trust(&root_dir, false).ok()?;
        let dir = create_trusted_dir_nofollow_path(
            &root_dir,
            &["helpers", helper, &shard_str, key],
            true,
        )
        .ok()?;
        Some((
            self.root
                .join("helpers")
                .join(helper)
                .join(shard_str)
                .join(key),
            dir,
        ))
    }

    fn open_root_dir(&self) -> Option<Dir> {
        open_leaf_dir_nofollow(&self.root)
    }

    fn ensure_root_dir(&self) -> std::io::Result<Dir> {
        ensure_leaf_dir_nofollow(&self.root, true)
    }
}

/// Whether `helper` is a single safe ASCII directory segment (e.g. `"goextract"`).
fn is_valid_helper_name(helper: &str) -> bool {
    !helper.is_empty()
        && helper.len() <= 64
        && helper
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The subdirectory a key or hash is filed under, or `None` when it is not a hex digest.
///
/// Keys are validated here rather than trusted: a key reaches the store from a hash function today,
/// and restricting it to hex is what keeps that true no matter what a future caller passes. It also
/// keeps one directory from collecting every entry a machine ever wrote.
fn shard(key: &str) -> Option<String> {
    if key.len() < 2 || key.len() > MAX_KEY_LEN || !key.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(key.get(..2)?.to_string())
}

fn clean_no_parent_dir(path: &Path) -> Option<PathBuf> {
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    let clean: PathBuf = path.components().collect();
    if clean.as_os_str().is_empty() {
        return None;
    }
    Some(clean)
}

/// Open `path` atomically without following a symlink on its final component, by opening its
/// parent directory and invoking `open_dir_nofollow` on the leaf name.
///
/// Refuses paths containing `..` so parent traversal cannot bypass a symlinked component.
fn open_leaf_dir_nofollow(path: &Path) -> Option<Dir> {
    let clean = clean_no_parent_dir(path)?;
    match (clean.parent(), clean.file_name()) {
        (Some(parent), Some(leaf)) => {
            let parent_handle = if parent.as_os_str().is_empty() {
                Dir::open_ambient_dir(".", ambient_authority()).ok()?
            } else {
                Dir::open_ambient_dir(parent, ambient_authority()).ok()?
            };
            parent_handle.open_dir_nofollow(leaf).ok()
        }
        _ => Dir::open_ambient_dir(&clean, ambient_authority()).ok(),
    }
}

/// Open or create `path` atomically without following a symlink on its final component.
///
/// Missing ancestor directories are created first (privately with `0700` on Unix when `private` is
/// true), and the leaf directory is opened/created through its parent handle with `open_dir_nofollow`.
fn ensure_leaf_dir_nofollow(path: &Path, private: bool) -> std::io::Result<Dir> {
    let clean = clean_no_parent_dir(path).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory path must not be empty or contain parent-directory traversal",
        )
    })?;
    match (clean.parent(), clean.file_name()) {
        (Some(parent), Some(leaf)) => {
            let parent_handle = if parent.as_os_str().is_empty() {
                Dir::open_ambient_dir(".", ambient_authority())?
            } else {
                match Dir::open_ambient_dir(parent, ambient_authority()) {
                    Ok(dir) => dir,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if private {
                            create_dir_all_private(parent)?;
                        } else {
                            std::fs::create_dir_all(parent)?;
                        }
                        Dir::open_ambient_dir(parent, ambient_authority())?
                    }
                    Err(err) => return Err(err),
                }
            };
            create_single_dir_nofollow(&parent_handle, leaf, private)
        }
        _ => Dir::open_ambient_dir(&clean, ambient_authority()),
    }
}

fn create_single_dir_nofollow(
    parent: &Dir,
    leaf: &std::ffi::OsStr,
    private: bool,
) -> std::io::Result<Dir> {
    match parent.open_dir_nofollow(leaf) {
        Ok(dir) => Ok(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            let builder = {
                use cap_std::fs::DirBuilderExt;
                let mut builder = cap_std::fs::DirBuilder::new();
                if private {
                    builder.mode(0o700);
                }
                builder
            };
            #[cfg(not(unix))]
            let builder = {
                let _ = private;
                cap_std::fs::DirBuilder::new()
            };
            match parent.create_dir_with(leaf, &builder) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            parent.open_dir_nofollow(leaf)
        }
        Err(err) => Err(err),
    }
}

fn open_dir_nofollow_path(root: &Dir, segments: &[&str]) -> Option<Dir> {
    let mut current = root.try_clone().ok()?;
    for segment in segments {
        current = current.open_dir_nofollow(segment).ok()?;
    }
    Some(current)
}

fn create_dir_nofollow_path(root: &Dir, segments: &[&str], private: bool) -> std::io::Result<Dir> {
    let mut current = root.try_clone()?;
    for segment in segments {
        current = create_single_dir_nofollow(&current, std::ffi::OsStr::new(segment), private)?;
    }
    Ok(current)
}

#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Verify that an opened directory handle is owned by the current user and not writable by
/// untrusted users. When `strict_group` is true, both group-write and world-write bits (`0o022`)
/// are forbidden; otherwise world-write (`0o002`) is forbidden.
#[cfg(unix)]
fn verify_dir_trust(dir: &Dir, strict_group: bool) -> std::io::Result<()> {
    let stat = rustix::fs::fstat(dir).map_err(std::io::Error::from)?;
    let forbidden_bits = if strict_group { 0o022 } else { 0o002 };
    if stat.st_uid != current_euid() || (stat.st_mode & forbidden_bits) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "directory is not owned exclusively by the current user with safe permissions",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn verify_dir_trust(_dir: &Dir, _strict_group: bool) -> std::io::Result<()> {
    Ok(())
}

fn create_trusted_dir_nofollow_path(
    root: &Dir,
    segments: &[&str],
    private: bool,
) -> std::io::Result<Dir> {
    let mut current = root.try_clone()?;
    for segment in segments {
        current = create_single_dir_nofollow(&current, std::ffi::OsStr::new(segment), private)?;
        verify_dir_trust(&current, true)?;
    }
    Ok(current)
}

/// Open or create `base/<segments...>` privately (`0700` on Unix) without following symlinks on
/// `base`'s leaf or any child segment, verifying owner UID and non-group/world-writable mode on
/// `base` and every child segment so executables are never cached in untrusted storage.
pub(crate) fn open_private_dir_under(
    base: &Path,
    segments: &[&str],
) -> std::io::Result<(PathBuf, Dir)> {
    let base_dir = ensure_leaf_dir_nofollow(base, true)?;
    verify_dir_trust(&base_dir, true)?;
    let leaf_dir = create_trusted_dir_nofollow_path(&base_dir, segments, true)?;
    let mut path = base.to_path_buf();
    for segment in segments {
        path.push(segment);
    }
    Ok((path, leaf_dir))
}

#[cfg(unix)]
pub(crate) fn open_readonly_nofollow_nonblock(
    dir: &Dir,
    name: &str,
) -> std::io::Result<std::fs::File> {
    use rustix::fs::{openat, Mode, OFlags};

    // Single atomic openat(2) with O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC:
    // - O_NOFOLLOW rejects symlinks without a check-then-open race.
    // - O_NONBLOCK returns immediately on a FIFO instead of blocking for a writer.
    let owned = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    Ok(std::fs::File::from(owned))
}

#[cfg(not(unix))]
pub(crate) fn open_readonly_nofollow_nonblock(
    dir: &Dir,
    name: &str,
) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(name, &options)
        .map(cap_std::fs::File::into_std)
}

#[cfg(unix)]
pub(crate) fn open_lock_file_nofollow(dir: &Dir, name: &str) -> std::io::Result<std::fs::File> {
    use rustix::fs::{openat, Mode, OFlags};

    let owned = openat(
        dir,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(std::io::Error::from)?;
    let file = std::fs::File::from(owned);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock path is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
pub(crate) fn open_lock_file_nofollow(dir: &Dir, name: &str) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options)?.into_std();
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock path is not a regular file",
        ));
    }
    Ok(file)
}

/// Read a single regular file `name` inside `dir` up to `max_bytes`, never following symlinks or
/// blocking on non-regular files (e.g. FIFOs).
pub(crate) fn read_bounded_in_dir(dir: &Dir, name: &str, max_bytes: u64) -> Option<Vec<u8>> {
    let file = open_readonly_nofollow_nonblock(dir, name).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::with_capacity(
        usize::try_from(meta.len())
            .unwrap_or(0)
            .min(64 * 1024 * 1024),
    );
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len <= max_bytes) {
        Some(bytes)
    } else {
        None
    }
}

/// Read `name` under `root/<segments...>` without following symlinks in any segment or the leaf
/// file, bounded to `max_bytes` and non-blocking on non-regular files.
pub(crate) fn read_bounded_under(
    root: &Path,
    segments: &[&str],
    name: &str,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let root_dir = Dir::open_ambient_dir(root, ambient_authority()).ok()?;
    let leaf_dir = open_dir_nofollow_path(&root_dir, segments)?;
    read_bounded_in_dir(&leaf_dir, name, max_bytes)
}

/// Read a single file `name` directly inside `dir` (opened through its parent with
/// `open_dir_nofollow`), bounded to `max_bytes` with atomic no-follow / non-blocking open.
pub(crate) fn read_bounded_in_path(dir: &Path, name: &str, max_bytes: u64) -> Option<Vec<u8>> {
    let handle = open_leaf_dir_nofollow(dir)?;
    read_bounded_in_dir(&handle, name, max_bytes)
}

/// Remove `name` under `root/<segments...>` without following symlinks in any directory segment.
pub(crate) fn remove_file_under(root: &Path, segments: &[&str], name: &str) {
    let Ok(root_dir) = Dir::open_ambient_dir(root, ambient_authority()) else {
        return;
    };
    let Some(leaf_dir) = open_dir_nofollow_path(&root_dir, segments) else {
        return;
    };
    let _ = leaf_dir.remove_file(name);
}

/// Atomically write `bytes` to `name` inside `dir` using a unique `create_new(true)` temporary
/// file with `FollowSymlinks::No`, so concurrent writers never collide and readers see either a
/// complete record or the previous one.
pub(crate) fn write_atomically_in_dir(dir: &Dir, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let (temporary, mut file) = create_unique_temporary_in_dir(dir, name)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = dir.remove_file(&temporary);
        return Err(err);
    }
    drop(file);
    if let Err(err) = dir.rename(&temporary, dir, name) {
        let _ = dir.remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

/// Atomically write `bytes` to `root/<segments...>/<name>`, creating missing segments safely with
/// no-follow directory opens so symlinked directories are never written through.
pub(crate) fn write_atomically_under(
    root: &Path,
    segments: &[&str],
    name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    let root_dir = Dir::open_ambient_dir(root, ambient_authority())?;
    let leaf_dir = create_dir_nofollow_path(&root_dir, segments, false)?;
    write_atomically_in_dir(&leaf_dir, name, bytes)
}

/// Atomically write `bytes` to `dir/<name>`, opening/creating `dir` through its parent with
/// `open_dir_nofollow` so a symlinked cache directory is never written through.
pub(crate) fn write_atomically_in_path(
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    let handle = ensure_leaf_dir_nofollow(dir, false)?;
    write_atomically_in_dir(&handle, name, bytes)
}

/// Create a unique temporary file beside `name` inside `dir` using `create_new(true)` and
/// `FollowSymlinks::No`.
pub(crate) fn create_unique_temporary_in_dir(
    dir: &Dir,
    name: &str,
) -> std::io::Result<(String, std::fs::File)> {
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = STORE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temporary = format!(".{name}.{pid}.{seq}.tmp");
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        match dir.open_with(&temporary, &options) {
            Ok(file) => return Ok((temporary, file.into_std())),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate a unique temporary store path",
    ))
}

fn is_shard_temp_file(file_str: &str, shard_str: &str, suffix: &str) -> bool {
    let Some(rest) = file_str
        .strip_prefix('.')
        .and_then(|s| s.strip_suffix(".tmp"))
    else {
        return false;
    };
    let Some((before_seq, seq_str)) = rest.rsplit_once('.') else {
        return false;
    };
    let Some((entry_name, pid_str)) = before_seq.rsplit_once('.') else {
        return false;
    };
    if pid_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || seq_str.is_empty()
        || !seq_str.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    entry_name
        .strip_suffix(suffix)
        .is_some_and(|key| shard(key).as_deref() == Some(shard_str))
}

/// Best-effort bounded retention for one store namespace: remove oldest entries (never
/// `(keep_shard, keep_name)`) whenever entry count exceeds `max_entries` or total bytes exceeds
/// `max_total_bytes`.
///
/// Traverses ONLY real non-symlinked 2-hex-char shard directories via capability-relative
/// `open_dir_nofollow`, considers ONLY real non-symlinked files matching
/// `<valid_hex_key>.<namespace.extension()>` whose shard prefix matches the containing shard
/// directory, and reclaims abandoned `.tmp` files older than [`ABANDONED_TMP_AGE`].
fn prune_namespace(
    ns_dir: &Dir,
    namespace: Namespace,
    keep_shard: &str,
    keep_name: &str,
    max_entries: usize,
    max_total_bytes: u64,
) {
    let Ok(shards) = ns_dir.read_dir(".") else {
        return;
    };
    let suffix = format!(".{}", namespace.extension());
    let now = SystemTime::now();
    let mut shard_dirs: Vec<(String, Dir)> = Vec::new();
    let mut entries: Vec<(SystemTime, u64, usize, String)> = Vec::new();
    let mut total_bytes = 0u64;
    for shard_entry in shards.flatten() {
        let shard_name = shard_entry.file_name();
        let Some(shard_str) = shard_name.to_str() else {
            continue;
        };
        if shard_str.len() != 2 || !shard_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(shard_dir) = ns_dir.open_dir_nofollow(shard_str) else {
            continue;
        };
        let Ok(files) = shard_dir.read_dir(".") else {
            continue;
        };
        let shard_idx = shard_dirs.len();
        let mut shard_has_entries = false;
        for file_entry in files.flatten() {
            let file_name = file_entry.file_name();
            let Some(file_str) = file_name.to_str() else {
                continue;
            };
            let Ok(meta) = shard_dir.symlink_metadata(file_str) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .map_or(SystemTime::UNIX_EPOCH, cap_std::time::SystemTime::into_std);
            if is_shard_temp_file(file_str, shard_str, &suffix) {
                if now
                    .duration_since(modified)
                    .is_ok_and(|age| age >= ABANDONED_TMP_AGE)
                {
                    let _ = shard_dir.remove_file(file_str);
                }
                continue;
            }
            let Some(key) = file_str.strip_suffix(&suffix) else {
                continue;
            };
            if shard(key).as_deref() != Some(shard_str) {
                continue;
            }
            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            entries.push((modified, len, shard_idx, file_str.to_string()));
            shard_has_entries = true;
        }
        if shard_has_entries {
            shard_dirs.push((shard_str.to_string(), shard_dir));
        }
    }
    if entries.len() <= max_entries && total_bytes <= max_total_bytes {
        return;
    }
    entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| shard_dirs[left.2].0.cmp(&shard_dirs[right.2].0))
            .then_with(|| left.3.cmp(&right.3))
    });
    let mut remaining_count = entries.len();
    for (_, len, shard_idx, file_name) in entries {
        if remaining_count <= max_entries && total_bytes <= max_total_bytes {
            break;
        }
        let (shard_str, shard_dir) = &shard_dirs[shard_idx];
        if shard_str == keep_shard && file_name == keep_name {
            continue;
        }
        let removed = match shard_dir.remove_file(&file_name) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if removed {
            remaining_count = remaining_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

/// Create `dir` and its parents, private to the invoking user.
///
/// gnr8 owns the directories it creates under the store root, so it creates them `0700`: the store
/// holds a binary this machine will execute, and a directory another local user can write into is a
/// directory that decides what runs. A directory that already exists keeps whatever mode it has —
/// that one is the user's own to choose.
#[cfg(unix)]
fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Where the store lives, given what the environment says — a pure function of its four readings.
///
/// Pure so the whole resolution matrix is testable without touching the process environment, which
/// is also what keeps the tests hermetic and safe to run in parallel.
fn resolve_root(
    override_value: Option<&str>,
    xdg_cache_home: Option<&str>,
    local_app_data: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(value) = override_value {
        let trimmed = value.trim();
        if OFF_VALUES
            .iter()
            .any(|off| trimmed.eq_ignore_ascii_case(off))
        {
            return None;
        }
        let path = Path::new(trimmed);
        // A relative store would follow the process's working directory, which is not a location: the
        // same command run from two directories would mean two stores. Only an absolute path names one.
        return path.is_absolute().then(|| path.to_path_buf());
    }
    Some(
        platform_cache_dir(xdg_cache_home, local_app_data, home)?
            .join(CACHE_DIR_NAME)
            .join(STORE_DIR_NAME),
    )
}

/// The platform's user cache directory: `%LOCALAPPDATA%`, `~/Library/Caches`, or `$XDG_CACHE_HOME`.
///
/// Each branch is the convention of the platform it names, taken as an idea rather than through a
/// dependency: fifteen lines of `std::env` answer it, and a directory layout is not a product fact
/// worth another crate in the tree.
fn platform_cache_dir(
    xdg_cache_home: Option<&str>,
    local_app_data: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if cfg!(windows) {
        return absolute(local_app_data);
    }
    if cfg!(target_os = "macos") {
        return Some(absolute(home)?.join("Library").join("Caches"));
    }
    // The XDG base directory specification says a relative $XDG_CACHE_HOME is invalid and must be
    // ignored, which lands on the same `~/.cache` the unset case uses.
    absolute(xdg_cache_home).or_else(|| Some(absolute(home)?.join(".cache")))
}

/// `value` as a path, when it is a non-empty absolute one.
fn absolute(value: Option<&str>) -> Option<PathBuf> {
    let path = Path::new(value?.trim());
    (path.is_absolute()).then(|| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{resolve_root, shard, Namespace, Store};
    use std::path::{Path, PathBuf};

    fn temp_store(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("gnr8-store-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_absolute_override_names_the_store_and_off_turns_sharing_off() {
        assert_eq!(
            resolve_root(Some("/tmp/shared"), None, None, Some("/home/u")),
            Some(PathBuf::from("/tmp/shared"))
        );
        for off in ["off", "OFF", "  Disabled ", "none"] {
            assert_eq!(
                resolve_root(Some(off), None, None, Some("/home/u")),
                None,
                "{off} must turn sharing off"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_a_location_turns_sharing_off_rather_than_guessing() {
        for value in ["", "   ", "relative/store", "./store", "~/store"] {
            assert_eq!(
                resolve_root(Some(value), None, None, Some("/home/u")),
                None,
                "{value:?} is not an absolute path and must not resolve to a store"
            );
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_default_follows_the_xdg_base_directory_specification() {
        assert_eq!(
            resolve_root(None, Some("/x/cache"), None, Some("/home/u")),
            Some(PathBuf::from("/x/cache/gnr8/store"))
        );
        assert_eq!(
            resolve_root(None, None, None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/gnr8/store"))
        );
        // A relative XDG_CACHE_HOME is invalid per the specification and is ignored.
        assert_eq!(
            resolve_root(None, Some("relative"), None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/gnr8/store"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_default_is_the_user_caches_directory() {
        assert_eq!(
            resolve_root(None, Some("/x/cache"), None, Some("/home/u")),
            Some(PathBuf::from("/home/u/Library/Caches/gnr8/store"))
        );
    }

    #[test]
    fn an_environment_with_no_home_shares_nothing_instead_of_failing() {
        assert_eq!(resolve_root(None, None, None, None), None);
    }

    #[test]
    fn a_key_that_is_not_a_hex_digest_is_not_a_key() {
        assert_eq!(shard("../../etc"), None);
        assert_eq!(shard("a/b"), None);
        assert_eq!(shard(""), None);
        assert_eq!(shard("a"), None);
        assert_eq!(shard(&"a".repeat(129)), None);
        assert_eq!(shard("deadbeef"), Some("de".to_string()));
    }

    #[test]
    fn a_published_entry_reads_back_and_a_missing_one_is_a_miss() {
        let root = temp_store("roundtrip");
        let store = Store::at(&root);
        assert_eq!(store.read(Namespace::Worker, "abcdef"), None);
        store.publish(Namespace::Worker, "abcdef", b"recorded");
        assert_eq!(
            store.read(Namespace::Worker, "abcdef").as_deref(),
            Some(b"recorded".as_slice())
        );
        store.discard(Namespace::Worker, "abcdef");
        assert_eq!(store.read(Namespace::Worker, "abcdef"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_namespaces_do_not_share_a_key_space() {
        let root = temp_store("namespaces");
        let store = Store::at(&root);
        store.publish(Namespace::Worker, "abcdef", b"worker");
        store.publish(Namespace::GoGinSource, "abcdef", b"source");
        assert_eq!(
            store.read(Namespace::Worker, "abcdef").as_deref(),
            Some(b"worker".as_slice())
        );
        assert_eq!(
            store.read(Namespace::GoGinSource, "abcdef").as_deref(),
            Some(b"source".as_slice())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_store_directory_that_does_not_exist_yet_is_created_on_publish() {
        let root = temp_store("create").join("not").join("there");
        let store = Store::at(&root);
        assert_eq!(store.read(Namespace::Worker, "abcdef"), None);
        store.publish(Namespace::Worker, "abcdef", b"recorded");
        assert!(store.read(Namespace::Worker, "abcdef").is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_blob_is_filed_under_its_own_content_hash() {
        let root = temp_store("blob");
        let store = Store::at(&root);
        let source = root.join("source.bin");
        std::fs::write(&source, b"binary bytes").unwrap();
        let hash = crate::manifest::blake3_hex(b"binary bytes");
        store.publish_blob(&hash, &source);
        let path = store.blob_path(&hash).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"binary bytes");
        assert!(path.starts_with(root.join("blobs")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn publishing_never_fails_a_run_even_when_the_store_cannot_be_written() {
        // A file where the store root must be a directory: every path under it is unwritable.
        let dir = temp_store("unwritable");
        let root = dir.join("root");
        std::fs::write(&root, b"not a directory").unwrap();
        let store = Store::at(&root);
        store.publish(Namespace::Worker, "abcdef", b"recorded");
        store.publish_blob("abcdef", Path::new("/nonexistent/source"));
        store.discard(Namespace::Worker, "abcdef");
        assert_eq!(store.read(Namespace::Worker, "abcdef"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_publishers_converge_and_leave_nothing_half_written() {
        let root = temp_store("concurrent");
        let store = Store::at(&root);
        let source = root.join("source.bin");
        std::fs::write(&source, b"blob bytes").unwrap();
        let hash = crate::manifest::blake3_hex(b"blob bytes");

        // Eight writers over three keys and one blob, the shape two worktrees generating at once
        // produce: every entry is either absent or whole, because each is renamed into place.
        std::thread::scope(|scope| {
            for index in 0..8 {
                let store = &store;
                let source = &source;
                let hash = &hash;
                scope.spawn(move || {
                    let key = format!("{:02x}{}", index % 3, "ab".repeat(31));
                    store.publish(Namespace::Worker, &key, b"recorded");
                    store.publish_blob(hash, source);
                    store.publish(Namespace::GoGinSource, &key, b"recorded");
                });
            }
        });

        for index in 0..3 {
            let key = format!("{:02x}{}", index, "ab".repeat(31));
            assert_eq!(
                store.read(Namespace::Worker, &key).as_deref(),
                Some(b"recorded".as_slice())
            );
            assert_eq!(
                store.read(Namespace::GoGinSource, &key).as_deref(),
                Some(b"recorded".as_slice())
            );
        }
        let blob = store.blob_path(&hash).unwrap();
        assert_eq!(std::fs::read(&blob).unwrap(), b"blob bytes");
        assert!(
            temporary_files(&root).is_empty(),
            "no half-written entry may be left behind: {:?}",
            temporary_files(&root)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Every `.<name>.<pid>.tmp` still under `dir`, which must be none once publishing has finished.
    fn temporary_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(temporary_files(&path));
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| std::path::Path::new(name).extension() == Some("tmp".as_ref()))
            {
                out.push(path);
            }
        }
        out
    }

    #[cfg(unix)]
    #[test]
    fn the_directories_gnr8_creates_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_store("private");
        let store = Store::at(root.join("store"));
        store.publish(Namespace::Worker, "abcdef", b"recorded");
        let mode = std::fs::metadata(root.join("store"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "the store root must be user-private");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn published_blobs_preserve_executable_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_store("blob-perms");
        let store = Store::at(root.join("store"));
        let source = root.join("worker-bin");
        std::fs::write(&source, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hash = "cd".repeat(32);
        store.publish_blob(&hash, &source);
        let blob = store.blob_path(&hash).unwrap();
        let mode = std::fs::metadata(&blob).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o111,
            0,
            "published blob must preserve executable bits (got {:o})",
            mode & 0o777
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_bounded_and_publish_bounded_enforce_size_and_retention_limits() {
        let root = temp_store("bounded");
        let store = Store::at(&root);

        // Oversized publish is skipped silently; bounded read rejects entries above limit.
        let k0 = format!("00{}", "a".repeat(62));
        store.publish_bounded(Namespace::EmissionMemo, &k0, &[1u8; 64], 32, 4, 1024);
        assert_eq!(store.read(Namespace::EmissionMemo, &k0), None);

        store.publish(Namespace::EmissionMemo, &k0, &[2u8; 64]);
        assert_eq!(store.read_bounded(Namespace::EmissionMemo, &k0, 32), None);
        assert_eq!(
            store
                .read_bounded(Namespace::EmissionMemo, &k0, 64)
                .map(|b| b.len()),
            Some(64)
        );
        store.discard(Namespace::EmissionMemo, &k0);

        // Retention prunes oldest entries when max_entries is exceeded while keeping the newest.
        let keys: Vec<String> = (1..=4)
            .map(|i| format!("{i:02x}{}", "b".repeat(62)))
            .collect();
        for key in &keys {
            store.publish_bounded(Namespace::EmissionMemo, key, &[3u8; 16], 64, 2, 1024);
        }
        let surviving: Vec<&String> = keys
            .iter()
            .filter(|key| store.read(Namespace::EmissionMemo, key).is_some())
            .collect();
        assert_eq!(surviving.len(), 2, "must retain at most max_entries");
        assert!(
            store
                .read(Namespace::EmissionMemo, keys.last().unwrap())
                .is_some(),
            "newest published entry must never be pruned"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn prune_namespace_ignores_unrelated_files_and_symlinked_shard_dirs() {
        use std::os::unix::fs::symlink;

        let root = temp_store("prune-strict");
        let store = Store::at(root.join("store"));
        let external = root.join("external");
        std::fs::create_dir_all(&external).unwrap();

        let ns_dir = Namespace::EmissionMemo.dir(store.root());
        let valid_shard = ns_dir.join("aa");
        std::fs::create_dir_all(&valid_shard).unwrap();

        // Unrelated files inside a valid shard dir and in a non-hex dir.
        let unrelated_txt = valid_shard.join("notes.txt");
        let wrong_prefix = valid_shard.join(format!("ff{}.memo", "1".repeat(62)));
        let non_hex = valid_shard.join(format!("aa{}.memo", "z".repeat(62)));
        std::fs::write(&unrelated_txt, b"keep-me").unwrap();
        std::fs::write(&wrong_prefix, b"keep-me").unwrap();
        std::fs::write(&non_hex, b"keep-me").unwrap();

        let non_hex_dir = ns_dir.join("extra");
        std::fs::create_dir_all(&non_hex_dir).unwrap();
        let extra_file = non_hex_dir.join(format!("aa{}.memo", "2".repeat(62)));
        std::fs::write(&extra_file, b"keep-me").unwrap();

        // A symlinked 2-hex shard dir pointing outside the store, containing a file with a valid
        // Store entry name.
        let external_entry = external.join(format!("bb{}.memo", "3".repeat(62)));
        std::fs::write(&external_entry, b"external-keep-me").unwrap();
        symlink(&external, ns_dir.join("bb")).unwrap();

        // Publish two real entries with max_entries = 1 to trigger pruning.
        let k1 = format!("aa{}", "0".repeat(62));
        let k2 = format!("aa{}", "9".repeat(62));
        store.publish_bounded(Namespace::EmissionMemo, &k1, b"first", 64, 1, 1024);
        store.publish_bounded(Namespace::EmissionMemo, &k2, b"second", 64, 1, 1024);

        assert_eq!(store.read(Namespace::EmissionMemo, &k1), None);
        assert_eq!(
            store.read(Namespace::EmissionMemo, &k2).as_deref(),
            Some(b"second".as_slice())
        );
        assert!(unrelated_txt.is_file(), "unrelated file must not be pruned");
        assert!(
            wrong_prefix.is_file(),
            "file whose key prefix does not match its shard must not be pruned"
        );
        assert!(non_hex.is_file(), "non-hex filename must not be pruned");
        assert!(
            extra_file.is_file(),
            "non-hex directory must not be traversed"
        );
        assert!(
            external_entry.is_file(),
            "symlinked shard directory must not be followed during pruning"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn publish_bounded_rejects_entries_exceeding_total_budget() {
        let root = temp_store("budget-cap");
        let store = Store::at(&root);
        let k_big = format!("05{}", "c".repeat(62));
        store.publish_bounded(Namespace::EmissionMemo, &k_big, &[9u8; 3], 10, 4, 2);
        assert_eq!(
            store.read(Namespace::EmissionMemo, &k_big),
            None,
            "entry larger than max_total_bytes must not be published"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn store_operations_refuse_symlinked_namespace_and_shard_dirs_and_fifos() {
        use std::os::unix::fs::symlink;

        let root = temp_store("nofollow-all");
        let store = Store::at(root.join("store"));
        let external = root.join("external");
        std::fs::create_dir_all(&external).unwrap();

        // Case 1: Symlinked shard directory `emission/bb -> external`.
        let ns_dir = Namespace::EmissionMemo.dir(store.root());
        std::fs::create_dir_all(&ns_dir).unwrap();
        let ext_key = format!("bb{}", "4".repeat(62));
        let ext_file = external.join(format!("{ext_key}.memo"));
        std::fs::write(&ext_file, b"untouched-external").unwrap();
        symlink(&external, ns_dir.join("bb")).unwrap();

        assert_eq!(store.read(Namespace::EmissionMemo, &ext_key), None);
        assert_eq!(
            store.read_bounded(Namespace::EmissionMemo, &ext_key, 1024),
            None
        );
        store.publish(Namespace::EmissionMemo, &ext_key, b"overwrite");
        store.publish_bounded(
            Namespace::EmissionMemo,
            &ext_key,
            b"overwrite",
            1024,
            1,
            1024,
        );
        store.discard(Namespace::EmissionMemo, &ext_key);
        assert_eq!(
            std::fs::read(&ext_file).unwrap(),
            b"untouched-external",
            "symlinked shard dir must never be read, overwritten, or deleted through"
        );

        // Case 2: Symlinked namespace directory `gofmt -> external_ns`.
        let external_ns = root.join("external-ns");
        std::fs::create_dir_all(external_ns.join("cc")).unwrap();
        let ns_key = format!("cc{}", "5".repeat(62));
        let ns_ext_file = external_ns.join("cc").join(format!("{ns_key}.json"));
        std::fs::write(&ns_ext_file, b"untouched-ns").unwrap();
        symlink(&external_ns, Namespace::GofmtMemo.dir(store.root())).unwrap();

        let ns_key_2 = format!("cc{}", "6".repeat(62));
        assert_eq!(store.read(Namespace::GofmtMemo, &ns_key), None);
        assert_eq!(
            store.read_bounded(Namespace::GofmtMemo, &ns_key, 1024),
            None
        );
        store.publish_bounded(Namespace::GofmtMemo, &ns_key_2, b"new", 1024, 1, 1024);
        store.discard(Namespace::GofmtMemo, &ns_key);
        assert_eq!(
            std::fs::read(&ns_ext_file).unwrap(),
            b"untouched-ns",
            "symlinked namespace dir must never be read, written, discarded, or pruned through"
        );

        // Case 3: FIFO at an entry path must return None immediately without blocking.
        let fifo_shard = ns_dir.join("dd");
        std::fs::create_dir_all(&fifo_shard).unwrap();
        let fifo_key = format!("dd{}", "7".repeat(62));
        let fifo_path = fifo_shard.join(format!("{fifo_key}.memo"));
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo available on Unix");
        assert!(status.success());
        assert_eq!(
            store.read_bounded(Namespace::EmissionMemo, &fifo_key, 1024),
            None
        );
        assert_eq!(store.read(Namespace::EmissionMemo, &fifo_key), None);

        // Case 4: Symlinked store root (both directly and via `sub/..`) must be refused.
        let real_target = root.join("real-target");
        std::fs::create_dir_all(real_target.join("sub")).unwrap();
        let real_store = Store::at(&real_target);
        let root_key = format!("ee{}", "8".repeat(62));
        real_store.publish(Namespace::EmissionMemo, &root_key, b"inside-real");
        let symlinked_root = root.join("store-link");
        symlink(&real_target, &symlinked_root).unwrap();

        for candidate in [symlinked_root.clone(), symlinked_root.join("sub/..")] {
            let linked_store = Store::at(&candidate);
            assert_eq!(linked_store.read(Namespace::EmissionMemo, &root_key), None);
            assert_eq!(
                linked_store.read_bounded(Namespace::EmissionMemo, &root_key, 1024),
                None
            );
            linked_store.publish(Namespace::EmissionMemo, &root_key, b"overwrite");
            linked_store.discard(Namespace::EmissionMemo, &root_key);
        }
        assert_eq!(
            real_store
                .read(Namespace::EmissionMemo, &root_key)
                .as_deref(),
            Some(b"inside-real".as_slice()),
            "symlinked store root (directly or via `..`) must never be accessed"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prune_namespace_reclaims_abandoned_temporaries_but_keeps_recent_ones() {
        let root = temp_store("prune-tmp");
        let store = Store::at(root.join("store"));
        let k1 = format!("aa{}", "1".repeat(62));
        let k2 = format!("aa{}", "2".repeat(62));
        store.publish_bounded(Namespace::EmissionMemo, &k1, b"one", 64, 4, 1024);

        let shard_dir = Namespace::EmissionMemo.dir(store.root()).join("aa");
        let stale_tmp = shard_dir.join(format!(".{k1}.memo.9999.0.tmp"));
        let fresh_tmp = shard_dir.join(format!(".{k1}.memo.9999.1.tmp"));
        std::fs::write(&stale_tmp, b"abandoned").unwrap();
        std::fs::write(&fresh_tmp, b"in-flight").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(&stale_tmp)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        store.publish_bounded(Namespace::EmissionMemo, &k2, b"two", 64, 4, 1024);
        assert!(
            !stale_tmp.exists(),
            "abandoned temp file older than threshold must be reclaimed"
        );
        assert!(
            fresh_tmp.is_file(),
            "recent in-flight temp file must not be touched"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn open_helper_dir_validates_names_creates_private_dirs_and_rejects_symlinks() {
        let root = temp_store("helper-dir");
        let store = Store::at(root.join("store"));
        let key = format!("ab{}", "c".repeat(62));

        for bad_helper in ["", ".", "..", "a/b", "a\\b", "bad name"] {
            assert!(
                store.open_helper_dir(bad_helper, &key).is_none(),
                "invalid helper name {bad_helper:?} must be rejected"
            );
        }
        assert!(store.open_helper_dir("goextract", "not-hex").is_none());

        let (path, _dir) = store
            .open_helper_dir("goextract", &key)
            .expect("valid helper dir");
        assert_eq!(
            path,
            store
                .root()
                .join("helpers")
                .join("goextract")
                .join("ab")
                .join(&key)
        );
        assert!(path.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            for dir_path in [
                store.root().to_path_buf(),
                store.root().join("helpers"),
                store.root().join("helpers/goextract"),
                store.root().join("helpers/goextract/ab"),
                path.clone(),
            ] {
                let mode = std::fs::metadata(&dir_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} must be 0700", dir_path.display());
            }

            let outside = root.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            let sym_key = format!("cd{}", "e".repeat(62));

            // Symlink at leaf key directory is rejected.
            let shard_dir = store.root().join("helpers/goextract/cd");
            std::fs::create_dir_all(&shard_dir).unwrap();
            std::os::unix::fs::symlink(&outside, shard_dir.join(&sym_key)).unwrap();
            assert!(store.open_helper_dir("goextract", &sym_key).is_none());

            // Symlink at store root is rejected.
            let linked_root = root.join("linked-store");
            std::os::unix::fs::symlink(store.root(), &linked_root).unwrap();
            let linked_store = Store::at(linked_root);
            assert!(linked_store.open_helper_dir("goextract", &key).is_none());

            // World-writable store root or world/group-writable temp base is rejected.
            let ww_store_root = root.join("ww-store");
            std::fs::create_dir_all(&ww_store_root).unwrap();
            std::fs::set_permissions(&ww_store_root, std::fs::Permissions::from_mode(0o777))
                .unwrap();
            let ww_store = Store::at(ww_store_root.clone());
            assert!(
                ww_store.open_helper_dir("goextract", &key).is_none(),
                "0777 store root must be rejected for helper storage"
            );

            let ww_temp_base = root.join("ww-temp-base");
            std::fs::create_dir_all(&ww_temp_base).unwrap();
            for bad_mode in [0o770, 0o777] {
                std::fs::set_permissions(&ww_temp_base, std::fs::Permissions::from_mode(bad_mode))
                    .unwrap();
                assert!(
                    super::open_private_dir_under(&ww_temp_base, &[&key]).is_err(),
                    "mode {bad_mode:04o} temporary cache base must be rejected"
                );
            }
            let _ =
                std::fs::set_permissions(&ww_store_root, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&ww_temp_base, std::fs::Permissions::from_mode(0o700));
        }

        let _ = std::fs::remove_dir_all(root);
    }
}
