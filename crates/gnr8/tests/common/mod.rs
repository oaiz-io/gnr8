use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Return a per-process cache store directory under `CARGO_TARGET_TMPDIR`.
///
/// Each test binary process gets its own unique `<prefix>-<pid>-<nanos>` directory so concurrent
/// test runs never delete or poison each other's cache, and edits across runs never hit stale
/// cached artifacts. Prior directories owned by exited processes are swept on startup so repeated
/// runs do not accumulate unbounded disk usage.
pub(crate) fn per_process_store(store: &'static OnceLock<PathBuf>, prefix: &str) -> &'static Path {
    store.get_or_init(|| {
        let tmp_root = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = tmp_root.join(format!("{prefix}-{pid}-{nanos}"));
        std::fs::create_dir_all(&dir)
            .unwrap_or_else(|err| panic!("create per-process store {}: {err}", dir.display()));
        sweep_stale_stores(tmp_root, prefix, &dir);
        dir
    })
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
        let Some(rest) = name.strip_prefix(&dir_prefix) else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('-') else {
            continue;
        };
        let Ok(owner_pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if owner_is_stale(&path, owner_pid) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn owner_is_stale(path: &Path, owner_pid: u32) -> bool {
    if owner_pid == std::process::id() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = path;
        !Path::new(&format!("/proc/{owner_pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        const STALE_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
            .is_some_and(|age| age > STALE_AGE)
    }
}
