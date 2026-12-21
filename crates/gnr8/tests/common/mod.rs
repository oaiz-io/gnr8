use fs2::FileExt as _;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-process cache store directory paired with an OS-held exclusive lock file.
pub(crate) struct PerProcessStore {
    dir: PathBuf,
    /// Held open for the lifetime of the test binary so the OS releases the exclusive lock
    /// automatically on exit (including abnormal termination) across all platforms and PID
    /// namespaces.
    _lock: File,
}

/// Return a per-process cache store directory under `CARGO_TARGET_TMPDIR`.
///
/// Each test binary process creates and exclusively locks `<prefix>-<pid>-<nanos>.lock` before
/// creating `<prefix>-<pid>-<nanos>`, so concurrent test runs never delete or poison each other's
/// cache and edits across runs never hit stale cached artifacts. Prior stores whose lock can be
/// acquired non-blockingly are reaped on startup so repeated runs do not accumulate disk usage.
pub(crate) fn per_process_store(
    store: &'static OnceLock<PerProcessStore>,
    prefix: &str,
) -> &'static Path {
    &store
        .get_or_init(|| {
            let tmp_root = Path::new(env!("CARGO_TARGET_TMPDIR"));
            std::fs::create_dir_all(tmp_root).unwrap_or_else(|err| {
                panic!("create cargo target tmpdir {}: {err}", tmp_root.display())
            });
            let pid = std::process::id();
            let base_nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let mut attempt = 0u128;
            let (dir, lock) = loop {
                let stem = format!("{prefix}-{pid}-{}", base_nanos.saturating_add(attempt));
                let lock_path = tmp_root.join(format!("{stem}.lock"));
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(lock) => {
                        lock.lock_exclusive().unwrap_or_else(|err| {
                            panic!("lock per-process store {}: {err}", lock_path.display())
                        });
                        let dir = tmp_root.join(&stem);
                        std::fs::create_dir_all(&dir).unwrap_or_else(|err| {
                            panic!("create per-process store {}: {err}", dir.display())
                        });
                        break (dir, lock);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        attempt += 1;
                    }
                    Err(err) => {
                        panic!("create store lock {}: {err}", lock_path.display());
                    }
                }
            };
            sweep_stale_stores(tmp_root, prefix, &dir);
            PerProcessStore { dir, _lock: lock }
        })
        .dir
}

fn sweep_stale_stores(tmp_root: &Path, prefix: &str, current: &Path) {
    let dir_prefix = format!("{prefix}-");
    let Ok(entries) = std::fs::read_dir(tmp_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&dir_prefix)
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        {
            continue;
        }
        let lock_path = tmp_root.join(format!("{name}.lock"));
        let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            continue;
        };
        if lock_file.try_lock_exclusive().is_ok() {
            let removed = match std::fs::remove_dir_all(&path) {
                Ok(()) => true,
                Err(err) => err.kind() == std::io::ErrorKind::NotFound,
            };
            drop(lock_file);
            if removed {
                let _ = std::fs::remove_file(&lock_path);
            }
        }
    }
}
