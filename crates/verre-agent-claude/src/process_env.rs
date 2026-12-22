use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use serde_json::Value;
use verre_agent_api::process::SpawnSpec;

pub(crate) const CLAUDE_CODE_ENTRYPOINT: &str = "CLAUDE_CODE_ENTRYPOINT";
pub(crate) const DEFAULT_ENTRYPOINT: &str = "verre";
pub(crate) const MCP_CONNECTION_NONBLOCKING: &str = "MCP_CONNECTION_NONBLOCKING";
const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";
const MAX_SETTINGS_BYTES: u64 = 256 * 1024;

/// Inherited variables from a host Claude Code session that would bind a child `claude` process to
/// the parent session if Verre is launched from inside Claude Code.
pub(crate) const HOST_SESSION_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

#[derive(Debug, Default)]
pub(crate) struct NativeSettings {
    pub(crate) env: BTreeMap<String, String>,
    compact_windows: BTreeMap<String, u64>,
    pub(crate) fast_mode: Option<bool>,
    pub(crate) fast_mode_per_session_opt_in: Option<bool>,
    pub(crate) warning: Option<String>,
}

impl NativeSettings {
    pub(crate) fn context_windows(&self, spec: &SpawnSpec) -> crate::context::Windows {
        crate::context::Windows::new(self.context_window(spec), self.compact_windows.clone())
    }

    fn context_window(&self, spec: &SpawnSpec) -> Option<u64> {
        const KEY: &str = "CLAUDE_CODE_MAX_CONTEXT_TOKENS";
        let inherited = env::var(KEY).ok();
        get_env_value(&spec.env, KEY)
            .and_then(OsStr::to_str)
            .or_else(|| get_settings_env(&self.env, KEY))
            .or(inherited.as_deref())?
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|v| *v > 0)
    }
}

pub(crate) fn env_key_matches(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.to_str()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
    } else {
        key == OsStr::new(name)
    }
}

pub(crate) fn has_env_key(env: &BTreeMap<OsString, OsString>, name: &str) -> bool {
    env.keys().any(|key| env_key_matches(key, name))
}

pub(crate) fn get_env_value<'a>(
    env: &'a BTreeMap<OsString, OsString>,
    name: &str,
) -> Option<&'a OsStr> {
    env.iter()
        .find_map(|(key, value)| env_key_matches(key, name).then_some(value.as_os_str()))
}

pub(crate) fn get_settings_env<'a>(
    env: &'a BTreeMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    if cfg!(windows) {
        env.iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    } else {
        env.get(name).map(String::as_str)
    }
}

/// Resolves Claude's config directory without touching any files. When `projects` is a normal
/// `<config_dir>/projects` path, its parent is the config directory; isolated test temp dirs that
/// are not named `projects` only inspect `settings.json` inside that temp dir so tests never read
/// the developer's `~/.claude/settings.json`.
pub(crate) fn resolve_config_dir(spec: &SpawnSpec, projects: &Path) -> Option<PathBuf> {
    if let Some(dir) = get_env_value(&spec.env, CLAUDE_CONFIG_DIR)
        .and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if projects.file_name() == Some(OsStr::new("projects")) {
        return projects.parent().map(Path::to_path_buf);
    }
    if projects.join("settings.json").is_file() {
        return Some(projects.to_path_buf());
    }
    None
}

/// Reads Claude's user-level settings file (`<config_dir>/settings.json`) read-only.
/// Project `.claude/settings*.json` files inside a workspace are intentionally not read here so an
/// untrusted repository cannot opt the user into `fastMode` or override `CLAUDE_CODE_ENTRYPOINT`.
pub(crate) fn read_native_settings(config_dir: Option<&Path>) -> NativeSettings {
    let Some(path) = config_dir.map(|dir| dir.join("settings.json")) else {
        return NativeSettings::default();
    };
    let mut settings = NativeSettings::default();
    let value = match read_json_bounded(&path) {
        Ok(Some(value)) => value,
        Ok(None) => return settings,
        Err(reason) => {
            settings.warning = Some(format!("Could not read {}: {reason}", path.display()));
            return settings;
        }
    };
    if let Some(fast) = value.get("fastMode").and_then(Value::as_bool) {
        settings.fast_mode = Some(fast);
    }
    if let Some(per_session) = value
        .get("fastModePerSessionOptIn")
        .and_then(Value::as_bool)
    {
        settings.fast_mode_per_session_opt_in = Some(per_session);
    }
    if let Some(models) = value["modelSettings"].as_object() {
        for (model, options) in models {
            let Some(value) = options.get("autoCompactWindow") else {
                continue;
            };
            if let Some(window) = value.as_u64().filter(|n| *n >= 100_000) {
                settings.compact_windows.insert(model.clone(), window);
            } else if value != "auto" {
                settings.warning.get_or_insert_with(|| format!(
                    "Ignoring invalid modelSettings.autoCompactWindow in {}. Expected 'auto' or an integer of at least 100000.",
                    path.display()
                ));
            }
        }
    }
    if let Some(entries) = value.get("env").and_then(Value::as_object) {
        for (key, val) in entries {
            let text = match val {
                Value::String(text) => Some(text.clone()),
                Value::Number(num) => Some(num.to_string()),
                Value::Bool(flag) => Some(flag.to_string()),
                _ => None,
            };
            if let Some(text) = text {
                if cfg!(windows) {
                    settings
                        .env
                        .retain(|existing, _| !existing.eq_ignore_ascii_case(key));
                }
                settings.env.insert(key.clone(), text);
            }
        }
    }
    settings
}

fn read_json_bounded(path: &Path) -> std::result::Result<Option<Value>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(format!("exceeds {MAX_SETTINGS_BYTES} byte limit"));
    }
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(slice)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Prepares the child environment for every Claude Code process Verre launches:
/// 1. Strips inherited host Claude session variables (explicit `spec.env` values still win).
/// 2. Defaults `CLAUDE_CODE_ENTRYPOINT=verre` unless configured in Verre settings (`spec.env`) or
///    Claude's user `settings.json` `env` (Claude reads its entrypoint from process env at startup
///    before applying `settings.json` `env`, so Verre honors the user file first).
/// 3. On `--resume` / `--fork-session`, defaults `MCP_CONNECTION_NONBLOCKING=0` so the first turn
///    does not fire before MCP servers reconnect, unless configured by the user.
pub(crate) fn prepare_spawn_env(
    spec: &mut SpawnSpec,
    projects: &Path,
    resume: bool,
) -> NativeSettings {
    for key in HOST_SESSION_VARIABLES {
        spec.env_remove.insert((*key).into());
    }
    let config_dir = resolve_config_dir(spec, projects);
    let settings = read_native_settings(config_dir.as_deref());

    if !has_env_key(&spec.env, CLAUDE_CODE_ENTRYPOINT) {
        let entrypoint = get_settings_env(&settings.env, CLAUDE_CODE_ENTRYPOINT)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_ENTRYPOINT);
        spec.env
            .insert(CLAUDE_CODE_ENTRYPOINT.into(), entrypoint.into());
    }

    if resume
        && !has_env_key(&spec.env, MCP_CONNECTION_NONBLOCKING)
        && get_settings_env(&settings.env, MCP_CONNECTION_NONBLOCKING).is_none()
        && env::var_os(MCP_CONNECTION_NONBLOCKING).is_none()
    {
        spec.env
            .insert(MCP_CONNECTION_NONBLOCKING.into(), "0".into());
    }

    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_model_compact_windows_independently() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        for value in serde_json::json!(["auto", 99999, 0, "250000", null])
            .as_array()
            .unwrap()
        {
            let warns = value != "auto";
            let config = serde_json::json!({"modelSettings": {
                "valid":{"autoCompactWindow":100000}, "empty":{}, "other":{"autoCompactWindow":value}
            }});
            fs::write(&file, config.to_string()).unwrap();
            let settings = read_native_settings(Some(dir.path()));
            assert_eq!(settings.warning.is_some(), warns);
            assert_eq!(settings.compact_windows, [("valid".into(), 100_000)].into());
        }
    }

    #[test]
    fn entrypoint_precedence_and_host_session_scrub() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join(".claude");
        let projects = config_dir.join("projects");
        fs::create_dir_all(&projects).unwrap();

        // Default is `verre` and all host session variables are marked for removal.
        let mut spec = SpawnSpec::new("claude");
        prepare_spawn_env(&mut spec, &projects, false);
        assert_eq!(
            get_env_value(&spec.env, CLAUDE_CODE_ENTRYPOINT).and_then(OsStr::to_str),
            Some("verre")
        );
        for key in HOST_SESSION_VARIABLES {
            assert!(spec.env_remove.contains(OsStr::new(key)), "missing {key}");
        }
        assert!(!has_env_key(&spec.env, MCP_CONNECTION_NONBLOCKING));

        // User settings.json env overrides the `verre` default, including UTF-8 BOM & non-string env.
        fs::write(
            config_dir.join("settings.json"),
            "\u{feff}{\"env\":{\"CLAUDE_CODE_ENTRYPOINT\":\"from-settings\",\"MCP_CONNECTION_NONBLOCKING\":1,\"FLAG\":true},\"fastMode\":true,\"fastModePerSessionOptIn\":true}",
        )
        .unwrap();
        let mut spec = SpawnSpec::new("claude");
        let settings = prepare_spawn_env(&mut spec, &projects, true);
        assert_eq!(
            get_env_value(&spec.env, CLAUDE_CODE_ENTRYPOINT).and_then(OsStr::to_str),
            Some("from-settings")
        );
        assert_eq!(settings.fast_mode, Some(true));
        assert_eq!(settings.fast_mode_per_session_opt_in, Some(true));
        assert_eq!(
            get_settings_env(&settings.env, MCP_CONNECTION_NONBLOCKING),
            Some("1")
        );
        assert_eq!(get_settings_env(&settings.env, "FLAG"), Some("true"));
        assert!(!has_env_key(&spec.env, MCP_CONNECTION_NONBLOCKING));
        assert!(settings.warning.is_none());

        // Explicit Verre agent env wins over settings.json.
        let mut spec = SpawnSpec::new("claude");
        spec.env
            .insert(CLAUDE_CODE_ENTRYPOINT.into(), "from-verre-settings".into());
        prepare_spawn_env(&mut spec, &projects, false);
        assert_eq!(
            get_env_value(&spec.env, CLAUDE_CODE_ENTRYPOINT).and_then(OsStr::to_str),
            Some("from-verre-settings")
        );

        // Malformed settings.json surfaces a warning instead of failing silently.
        fs::write(config_dir.join("settings.json"), "{invalid json").unwrap();
        let broken = read_native_settings(Some(&config_dir));
        assert!(broken.warning.is_some());
    }

    #[test]
    fn resume_mcp_nonblocking_defaults_to_zero_and_respects_user_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join(".claude");
        let projects = config_dir.join("projects");
        fs::create_dir_all(&projects).unwrap();

        let mut spec = SpawnSpec::new("claude");
        prepare_spawn_env(&mut spec, &projects, true);
        if env::var_os(MCP_CONNECTION_NONBLOCKING).is_none() {
            assert_eq!(
                get_env_value(&spec.env, MCP_CONNECTION_NONBLOCKING).and_then(OsStr::to_str),
                Some("0")
            );
        }

        // Explicit MCP_CONNECTION_NONBLOCKING in user settings.json prevents the default override.
        fs::write(
            config_dir.join("settings.json"),
            r#"{"env":{"MCP_CONNECTION_NONBLOCKING":"1"}}"#,
        )
        .unwrap();
        let mut spec = SpawnSpec::new("claude");
        prepare_spawn_env(&mut spec, &projects, true);
        assert!(!has_env_key(&spec.env, MCP_CONNECTION_NONBLOCKING));

        // Explicit MCP_CONNECTION_NONBLOCKING in Verre agent env is preserved as-is.
        let mut spec = SpawnSpec::new("claude");
        spec.env
            .insert(MCP_CONNECTION_NONBLOCKING.into(), "1".into());
        prepare_spawn_env(&mut spec, &projects, true);
        assert_eq!(
            get_env_value(&spec.env, MCP_CONNECTION_NONBLOCKING).and_then(OsStr::to_str),
            Some("1")
        );
    }
}
