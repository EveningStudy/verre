//! A portable copy keeps its own data inside the folder it was unpacked into.
//!
//! macOS already ships a relocatable bundle, but Windows and Linux get an
//! installer, so the documented way to move the data directory is `VERRE_HOME`.
//! A `data` directory (or a `verre.portable` marker file) next to the executable
//! takes that role instead, before anything resolves a path, so the core lock,
//! settings, index, wire logs and the WebView profile all follow the environment
//! variable without a second code path.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// Beside the executable: an empty file that asks for portable behaviour.
const MARKER: &str = "verre.portable";

/// Beside the executable: where a portable copy keeps its data.
const DATA: &str = "data";

/// Keeps a portable window, its tray labels and its WebView profile apart from an
/// installed copy, which owns the shared single-instance lock and window title.
pub(crate) const TAG: &str = "portable";

static ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Claims `VERRE_HOME` for the folder beside the executable, once, before the core starts.
pub(crate) fn init() {
    let root = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .and_then(|dir| resolve(std::env::var_os("VERRE_HOME").as_deref(), &dir));
    let Some(root) = root else {
        return;
    };
    std::env::set_var("VERRE_HOME", &root);
    ENABLED.store(true, Ordering::Relaxed);
}

/// What a portable copy uses as its data directory, or None when an installed one should win.
fn resolve(explicit: Option<&OsStr>, dir: &Path) -> Option<PathBuf> {
    if explicit.is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let data = dir.join(DATA);
    (dir.join(MARKER).is_file() || data.is_dir()).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("verre-portable-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_data_folder_or_a_marker_file_asks_for_portable_behaviour() {
        let dir = scratch("detect");
        assert_eq!(resolve(None, &dir), None);

        std::fs::create_dir_all(dir.join(DATA)).unwrap();
        assert_eq!(resolve(None, &dir), Some(dir.join(DATA)));

        std::fs::remove_dir(dir.join(DATA)).unwrap();
        std::fs::write(dir.join(MARKER), b"").unwrap();
        assert_eq!(resolve(None, &dir), Some(dir.join(DATA)));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_explicit_verre_home_wins_over_the_folder_beside_the_executable() {
        let dir = scratch("explicit");
        std::fs::create_dir_all(dir.join(DATA)).unwrap();
        assert_eq!(resolve(Some(OsStr::new("/elsewhere")), &dir), None);
        assert_eq!(resolve(Some(OsStr::new("")), &dir), Some(dir.join(DATA)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
