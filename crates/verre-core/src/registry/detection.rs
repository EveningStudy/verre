use std::{env, path::PathBuf};
use verre_agent_api::detection::{search_directories, usable};

fn binary_candidates(command: &str) -> Vec<String> {
    if cfg!(windows) {
        let lower = command.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            vec![command.to_owned()]
        } else {
            vec![
                format!("{command}.exe"),
                format!("{command}.cmd"),
                format!("{command}.bat"),
            ]
        }
    } else {
        vec![command.to_owned()]
    }
}

#[cfg(all(feature = "claude", any(windows, target_os = "macos")))]
fn binary_name(command: &str) -> String {
    binary_candidates(command)
        .into_iter()
        .next()
        .unwrap_or_else(|| command.to_owned())
}

fn on_path(command: &str) -> Option<PathBuf> {
    let dirs = search_directories();
    find_in_dirs(command, &dirs)
}

fn find_in_dirs(command: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let names = binary_candidates(command);
    for dir in dirs {
        for name in &names {
            let candidate = dir.join(name);
            if usable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(feature = "claude")]
pub(super) fn claude() -> Option<PathBuf> {
    on_path("claude").or_else(claude_desktop)
}

#[cfg(feature = "claude")]
pub(super) fn on_path_or_claude(command: &str) -> Option<PathBuf> {
    if command.eq_ignore_ascii_case("claude") || command.eq_ignore_ascii_case("claude.exe") {
        claude()
    } else {
        on_path(command)
    }
}

#[cfg(feature = "claude")]
fn claude_desktop() -> Option<PathBuf> {
    #[cfg(windows)]
    let root = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)?
        .join("Claude-Data");
    #[cfg(target_os = "macos")]
    let root = env::home_dir()?.join("Library/Application Support/Claude");

    #[cfg(any(windows, target_os = "macos"))]
    {
        let dirs = std::fs::read_dir(&root).ok()?;
        let stores = std::iter::once(root.join("claude-code")).chain(
            dirs.filter_map(std::result::Result::ok)
                .map(|entry| entry.path().join("claude-code")),
        );
        latest_claude(stores)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

#[cfg(all(feature = "claude", any(windows, target_os = "macos")))]
fn latest_claude(stores: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for store in stores {
        for version in std::fs::read_dir(store).into_iter().flatten().flatten() {
            let name = version.file_name().to_string_lossy().into_owned();
            let Some(numbers) = name
                .trim_start_matches('v')
                .split('.')
                .map(|part| part.parse::<u64>().ok())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            for hash in std::fs::read_dir(version.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = hash.path().join(binary_name("claude"));
                if path.is_file() {
                    candidates.push((numbers.clone(), path));
                }
            }
        }
    }
    candidates.into_iter().max().map(|(_, path)| path)
}

#[cfg(feature = "acp")]
pub(super) fn acp(command: &str) -> Option<PathBuf> {
    match command {
        "devin" => on_path(command).or_else(devin_desktop),
        "kiro-cli" => on_path(command).or_else(kiro_install),
        "agy" => {
            let installed = if cfg!(windows) {
                env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .map(|root| root.join("agy/bin/agy.exe"))
                    .filter(|path| path.is_file())
            } else {
                None
            };
            on_path(command).or(installed)
        }
        "cursor-agent" => on_path(command).or_else(cursor_install),
        "codebuddy" => on_path(command).or_else(codebuddy_install),
        "traecli" => on_path(command).or_else(trae_install),
        _ => on_path(command),
    }
}

#[cfg(feature = "acp")]
fn codebuddy_install() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            for name in ["codebuddy.exe", "codebuddy.cmd"] {
                candidates.push(local.join("codebuddy/bin").join(name));
                candidates.push(
                    local
                        .join("Programs/WorkBuddy/resources/app.asar.unpacked/cli/bin")
                        .join(name),
                );
            }
        }
        if let Some(program_files) = env::var_os("ProgramFiles").map(PathBuf::from) {
            for name in ["codebuddy.exe", "codebuddy.cmd"] {
                candidates.push(
                    program_files
                        .join("WorkBuddy/resources/app.asar.unpacked/cli/bin")
                        .join(name),
                );
            }
        }
        candidates.into_iter().find(|path| usable(path))
    }
    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![PathBuf::from(
            "/Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/cli/bin/codebuddy",
        )];
        if let Some(home) = env::home_dir() {
            candidates.push(home.join(".local/bin/codebuddy"));
        }
        candidates.into_iter().find(|path| usable(path))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let path = env::home_dir()?.join(".local/bin/codebuddy");
        usable(&path).then_some(path)
    }
}

#[cfg(feature = "acp")]
fn trae_install() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let root = PathBuf::from(env::var_os("LOCALAPPDATA")?).join("trae-cli/bin");
        ["traecli.exe", "traecli.cmd"]
            .into_iter()
            .map(|name| root.join(name))
            .find(|path| usable(path))
    }
    #[cfg(not(windows))]
    {
        let path = env::home_dir()?.join(".local/bin/traecli");
        usable(&path).then_some(path)
    }
}

#[cfg(feature = "acp")]
fn cursor_install() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let root = PathBuf::from(env::var_os("LOCALAPPDATA")?).join("cursor-agent");
        ["cursor-agent.exe", "cursor-agent.cmd"]
            .into_iter()
            .map(|name| root.join(name))
            .find(|path| usable(path))
    }
    #[cfg(not(windows))]
    {
        let path = env::home_dir()?.join(".local/bin/cursor-agent");
        usable(&path).then_some(path)
    }
}

#[cfg(feature = "acp")]
fn kiro_install() -> Option<PathBuf> {
    #[cfg(windows)]
    let path = PathBuf::from(env::var_os("LOCALAPPDATA")?).join("Kiro-Cli/kiro-cli.exe");
    #[cfg(not(windows))]
    let path = env::home_dir()?.join(".local/bin/kiro-cli");
    usable(&path).then_some(path)
}

#[cfg(feature = "acp")]
fn devin_desktop() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        const NATIVE: &str = "resources/app/extensions/windsurf/devin/bin/devin.exe";
        devin_install_locations()
            .into_iter()
            .chain(
                env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .into_iter()
                    .flat_map(|local| [local.join("Programs/Devin"), local.join("Devin")]),
            )
            .chain(
                env::var_os("ProgramFiles")
                    .map(PathBuf::from)
                    .map(|root| root.join("Devin")),
            )
            .map(|root| root.join(NATIVE))
            .find(|file| file.is_file())
    }
    #[cfg(target_os = "macos")]
    {
        let path = PathBuf::from(
            "/Applications/Devin.app/Contents/Resources/app/extensions/windsurf/devin/bin/devin",
        );
        path.is_file().then_some(path)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

#[cfg(all(feature = "acp", windows))]
fn devin_install_locations() -> Vec<PathBuf> {
    use winreg::{enums::*, RegKey};

    let path = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    let mut roots = Vec::new();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let hive = RegKey::predef(hive);
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let Ok(uninstall) = hive.open_subkey_with_flags(path, KEY_READ | view) else {
                continue;
            };
            for name in uninstall.enum_keys().flatten() {
                let Ok(entry) = uninstall.open_subkey_with_flags(name, KEY_READ | view) else {
                    continue;
                };
                let Ok(display) = entry.get_value::<String, _>("DisplayName") else {
                    continue;
                };
                if display.to_ascii_lowercase().starts_with("devin") {
                    if let Ok(location) = entry.get_value::<String, _>("InstallLocation") {
                        let root = PathBuf::from(location.trim().trim_matches('"'));
                        if root.is_absolute() {
                            roots.push(root);
                        }
                    }
                }
            }
        }
    }
    roots
}

#[cfg(all(test, windows))]
#[test]
fn windows_detection_finds_cmd_and_prefers_exe() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = dir.path().join("gemini.cmd");
    std::fs::write(&cmd, "@echo off\r\n").unwrap();
    assert_eq!(
        find_in_dirs("gemini", &[dir.path().to_path_buf()]),
        Some(cmd)
    );

    let exe = dir.path().join("gemini.exe");
    std::fs::write(&exe, b"mz").unwrap();
    assert_eq!(
        find_in_dirs("gemini", &[dir.path().to_path_buf()]),
        Some(exe)
    );
}
