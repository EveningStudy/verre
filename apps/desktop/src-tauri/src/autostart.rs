use auto_launch::{AutoLaunch, AutoLaunchBuilder};

/// Passed by the login entry so a login launch starts in the tray instead of opening the window.
pub(crate) const LOGIN_ARG: &str = "--autostart";

/// Must stay the bundle's product name: the NSIS uninstaller deletes the Run value by that name.
const ENTRY_NAME: &str = "Verre";

pub(crate) fn launched_at_login() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == LOGIN_ARG)
}

pub(crate) fn is_enabled() -> Result<bool, String> {
    if crate::portable::enabled() {
        return Ok(false);
    }
    launcher()?.is_enabled().map_err(|error| error.to_string())
}

pub(crate) fn set_enabled(enabled: bool) -> Result<bool, String> {
    // A portable copy moves with its folder, so a login entry recorded now would point at a
    // path that may be gone by the next sign-in. The switch stays off and says why.
    if crate::portable::enabled() {
        if enabled {
            return Err("Start at sign-in is not available in a portable copy".into());
        }
        return Ok(false);
    }
    let launcher = launcher()?;
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|error| error.to_string())?;
    #[cfg(target_os = "windows")]
    if !enabled {
        forget_startup_approval();
    }
    launcher.is_enabled().map_err(|error| error.to_string())
}

/// Task Manager keeps an enabled flag next to each Run value; with the value gone it is residue.
#[cfg(target_os = "windows")]
fn forget_startup_approval() {
    if let Ok(key) = windows_registry::CURRENT_USER
        .options()
        .write()
        .open(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run")
    {
        let _ = key.remove_value(ENTRY_NAME);
    }
}

/// Registers for the current user only. Windows and XDG entries are a single command line, so
/// the program path is quoted; a launch agent lists arguments separately and takes it verbatim.
fn launcher() -> Result<AutoLaunch, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    #[cfg(target_os = "linux")]
    let exe = std::env::var_os("APPIMAGE")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or(exe);
    let path = exe.to_string_lossy();
    let mut builder = AutoLaunchBuilder::new();
    builder.set_app_name(ENTRY_NAME).set_args(&[LOGIN_ARG]);
    #[cfg(target_os = "macos")]
    builder
        .set_app_path(&path)
        .set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent)
        .set_bundle_identifiers(&["io.github.eveningstudy.verre"]);
    #[cfg(not(target_os = "macos"))]
    builder.set_app_path(&format!("\"{path}\""));
    #[cfg(target_os = "windows")]
    builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);
    builder.build().map_err(|error| error.to_string())
}
