use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use verre_agent_api::{AgentError, Result};
use verre_proto::{
    rpc::{
        AgentOptionsResult, ErrorCode, NotificationMode, RemoteDevice, RemoteSetParams, Settings,
        SettingsProblem,
    },
    QueuedMessage, RateLimit, RawEntry, SideAnswer, ThreadFork,
};

use crate::{internal, not_found, now};

const RAW_KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const RAW_TOTAL: u64 = 32 * 1024 * 1024;

pub struct Home {
    root: PathBuf,
    user_home: PathBuf,
    settings: Mutex<Settings>,
    settings_problem: Option<SettingsProblem>,
    state: Mutex<State>,
    recovery_lock: Mutex<()>,
    log_lock: Mutex<()>,
    _directory_lock: DirectoryLock,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct State {
    pub local_token: String,
    pub local_session_hashes: Vec<String>,
    pub devices: BTreeMap<String, Device>,
    pub threads: BTreeMap<String, ThreadOverlay>,
    pub projects: BTreeMap<String, ProjectOverlay>,
    pub options: BTreeMap<String, AgentOptionsResult>,
    pub prefs: BTreeMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentState>,
    /// The remote connection started from Settings, kept until the user stops it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteSetParams>,
    /// The address local network access was turned on at, so it resumes only on that network.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lan_address: Option<String>,
    /// The Web Push signing key (PKCS #8, base64url), created when a device first subscribes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_key: Option<String>,
    #[serde(skip_serializing_if = "Locations::is_default")]
    pub locations: Locations,
    /// Other machines this one is paired with, by id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, Host>,
    /// The loopback port in use, so `verre pair` finds the running core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Set while an update restarts Verre.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart: Option<crate::updater::Restart>,
    /// The last version automatic updates tried to install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_tried: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowPlacement>,
    /// Git worktrees by path, kept after Git has forgotten them while a session still runs there.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub worktrees: BTreeMap<String, Worktree>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(crate) struct Worktree {
    /// The repository's main folder.
    pub main: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Where the desktop window was last. The position is in the desktop shell's own units, the size
/// in logical pixels; for a maximized window both are what it returns to.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct WindowPlacement {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(crate) struct Host {
    pub name: String,
    pub address: String,
    /// The paired-device session the host gave this machine.
    pub session: String,
}

/// Folders chosen in Settings → Storage instead of the defaults inside the data folder.
#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Locations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick_chats: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<PathBuf>,
    /// Chosen quick chat folders that held chats when the location changed again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub earlier_quick_chats: Vec<PathBuf>,
    /// A voice folder move that has not finished, so the next start can settle it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_moving: Option<crate::locations::FolderMove>,
}

impl Locations {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AgentState {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rate_limits: Vec<RateLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limits_updated_at: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Device {
    #[serde(rename = "tokenHash", alias = "secret")]
    pub token_hash: String,
    /// Paired over the unencrypted local network, so the session is accepted only there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan: bool,
    pub details: RemoteDevice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<crate::push::PushSubscription>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct ThreadOverlay {
    pub title: Option<String>,
    /// The agent's own title when `title` was given. A different one later means the session
    /// was renamed in the agent's own app, and that name wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_base: Option<String>,
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_deny: bool,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_rolled_back: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_here: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ThreadFork>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct ProjectOverlay {
    pub name: Option<String>,
    pub pinned: bool,
    pub hidden: bool,
    #[serde(default)]
    pub added: bool,
}

impl Home {
    /// The data folder Verre uses unless it is started with another.
    pub fn default_root() -> Option<PathBuf> {
        std::env::var_os("VERRE_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(std::env::home_dir()?.join(".verre")))
    }

    pub fn discover() -> Result<Self> {
        let missing = || internal("Home directory unavailable");
        let user_home = std::env::home_dir().ok_or_else(missing)?;
        Self::open(Self::default_root().ok_or_else(missing)?, user_home)
    }

    /// The port and local token of the core that is running on the default data folder.
    pub fn running() -> Result<(u16, String)> {
        let root = Self::default_root().ok_or_else(|| internal("Home directory unavailable"))?;
        Self::running_at(&root)
    }

    pub(crate) fn running_at(root: &Path) -> Result<(u16, String)> {
        let stopped = || {
            not_found(format!(
                "Verre is not running on {}. Start it first, for example with verre serve.",
                root.display()
            ))
        };
        // Without a core holding the lock, another program could be listening on the saved port.
        let lock = root.join("core.lock");
        if !lock.exists() || lock_file(&lock).is_ok() {
            return Err(stopped());
        }
        let state: State = fs::read(root.join("state.json"))
            .and_then(|state| serde_json::from_slice(&state).map_err(io::Error::from))
            .map_err(|error| internal(format!("Could not read the Verre data folder: {error}")))?;
        Ok((state.port.ok_or_else(stopped)?, state.local_token))
    }

    pub fn open(root: PathBuf, user_home: PathBuf) -> Result<Self> {
        let root = std::path::absolute(root).map_err(internal)?;
        private_dir(&root).map_err(internal)?;
        let actual_root = fs::canonicalize(&root).map_err(internal)?;
        let directory_lock = directory_lock(&actual_root)?;
        #[cfg(unix)]
        tighten(&actual_root).map_err(internal)?;
        for name in ["raw", "logs", "side", "queue"] {
            let path = root.join(name);
            private_dir(&path).map_err(internal)?;
            let actual = fs::canonicalize(&path).map_err(internal)?;
            if actual != actual_root.join(name) {
                return Err(internal(
                    "Verre data subdirectory redirects outside its location",
                ));
            }
        }

        let config = root.join("config.json");
        let (stored, settings_problem) = read_config(&config)?;
        let settings = match stored {
            Some((mut settings, has_notifications)) => {
                if !has_notifications && !settings.notifications_enabled {
                    settings.notifications.mode = NotificationMode::Off;
                }
                crate::voice::fold_legacy_terms(&mut settings.voice);
                settings
            }
            None => {
                let settings = Settings::default();
                write(&config, &settings)?;
                settings
            }
        };
        let state_path = root.join("state.json");
        let mut state: State = read(&state_path)?.unwrap_or_default();
        let mut changed = state.local_token.is_empty();
        if changed {
            state.local_token = secret(32)?;
        }
        for device in state.devices.values_mut() {
            if !device.token_hash.starts_with("sha256:") {
                device.token_hash = device_token_hash(&device.token_hash);
                changed = true;
            }
        }
        if changed {
            write(&state_path, &state)?;
        }
        Ok(Self {
            root,
            user_home,
            settings: Mutex::new(settings),
            settings_problem,
            state: Mutex::new(state),
            recovery_lock: Mutex::new(()),
            log_lock: Mutex::new(()),
            _directory_lock: directory_lock,
        })
    }

    pub fn desktop_recovery(
        &self,
        update: Option<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        let _guard = self.recovery_lock.lock().unwrap();
        let path = self.root.join("desktop-recovery.json");
        if let Some(value) = update {
            // One set of drafts for this machine and one for each saved host.
            let limit = 2_000_000 * (1 + self.read_state(|state| state.hosts.len()));
            if !value.is_object() || value.to_string().len() > limit {
                return Err(internal("Invalid desktop recovery data"));
            }
            write(&path, &value)?;
            Ok(None)
        } else {
            match read::<serde_json::Value>(&path) {
                Ok(Some(value)) if value.is_object() => Ok(Some(value)),
                Ok(Some(_)) => {
                    self.log("Ignoring desktop-recovery.json with non-object root");
                    Ok(None)
                }
                Ok(None) => Ok(None),
                Err(error) => {
                    self.log(&format!("Ignoring corrupt desktop-recovery.json: {error}"));
                    Ok(None)
                }
            }
        }
    }

    /// Removes the WebView profiles the desktop app kept here up to 0.8.x. Only the native app,
    /// which replaced that shell, calls this: holding the data directory means none is in use.
    pub fn remove_webview_profiles(&self) {
        for name in ["webview", "webview-instances"] {
            match fs::remove_dir_all(self.root.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => self.log(&format!("Could not remove the old {name} folder: {error}")),
            }
        }
    }

    pub fn window(&self) -> Option<WindowPlacement> {
        self.read_state(|state| state.window.clone())
    }

    pub fn set_window(&self, placement: WindowPlacement) -> Result<()> {
        if self.window().as_ref() == Some(&placement) {
            return Ok(());
        }
        self.change_state(|state| state.window = Some(placement))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn user_home(&self) -> &Path {
        &self.user_home
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    pub(crate) fn settings_problem(&self) -> Option<SettingsProblem> {
        self.settings_problem.clone()
    }

    pub fn close_to_tray(&self) -> bool {
        self.settings.lock().unwrap().close_to_tray
    }

    pub fn local_token(&self) -> String {
        self.state.lock().unwrap().local_token.clone()
    }

    pub(crate) fn check_token(&self, token: &str) -> bool {
        equal(&self.state.lock().unwrap().local_token, token)
    }

    pub fn scratch_root(&self) -> Result<PathBuf> {
        if let Some(path) = self.read_state(|state| state.locations.quick_chats.clone()) {
            private_dir(&path).map_err(|error| {
                internal(format!(
                    "Could not open the quick chat folder {}: {error}",
                    path.display()
                ))
            })?;
            return Ok(crate::files::normalize(&path));
        }
        let path = self.root.join("scratch");
        private_dir(&path).map_err(internal)?;
        let actual = fs::canonicalize(&path).map_err(internal)?;
        let expected = fs::canonicalize(&self.root)
            .map_err(internal)?
            .join("scratch");
        if actual != expected {
            return Err(internal(
                "Verre scratch directory redirects outside its location",
            ));
        }
        Ok(crate::files::normalize(&actual))
    }

    pub fn voice_root(&self) -> Result<PathBuf> {
        if let Some(path) = self.read_state(|state| state.locations.voice.clone()) {
            return Ok(crate::files::normalize(&path));
        }
        let path = self.root.join("voice");
        if path.exists() {
            let actual = fs::canonicalize(&path).map_err(internal)?;
            let expected = fs::canonicalize(&self.root)
                .map_err(internal)?
                .join("voice");
            if actual != expected {
                return Err(internal(
                    "Verre voice directory redirects outside its location",
                ));
            }
            return Ok(crate::files::normalize(&actual));
        }
        Ok(self.default_dir("voice"))
    }

    /// Where a folder of Verre's data goes when the user has not chosen another place.
    pub(crate) fn default_dir(&self, name: &str) -> PathBuf {
        crate::files::normalize(&self.root).join(name)
    }

    pub(crate) fn locations(&self) -> Locations {
        self.read_state(|state| state.locations.clone())
    }

    /// Every folder holding Verre's quick chats: the one new chats go to, the earlier chosen
    /// ones from newest to oldest, then the default.
    pub fn quick_chat_dirs(&self) -> Vec<PathBuf> {
        let locations = self.locations();
        let default = self.default_dir("scratch");
        let current = locations
            .quick_chats
            .map(|dir| crate::files::normalize(&dir))
            .unwrap_or_else(|| default.clone());
        let mut dirs = vec![current];
        for dir in locations
            .earlier_quick_chats
            .iter()
            .rev()
            .map(|dir| crate::files::normalize(dir))
            .chain([default])
        {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// New quick chats go to `dir`, or to the default when it is `None`. The previous chosen
    /// folder is remembered while it holds chats, so they are still recognised as quick chats.
    pub(crate) fn set_quick_chat_dir(&self, dir: Option<PathBuf>) -> Result<()> {
        let dir = match dir {
            Some(dir) => {
                private_dir(&dir).map_err(|error| {
                    internal(format!("Could not create {}: {error}", dir.display()))
                })?;
                Some(crate::files::normalize(&dir))
            }
            None => None,
        };
        self.change_state(|state| {
            let locations = &mut state.locations;
            if let Some(previous) = locations.quick_chats.take() {
                // A folder that cannot be read right now, such as one on a drive that is not
                // connected, may still hold chats.
                let empty =
                    fs::read_dir(&previous).is_ok_and(|mut entries| entries.next().is_none());
                if !empty
                    && dir.as_ref() != Some(&previous)
                    && !locations.earlier_quick_chats.contains(&previous)
                {
                    locations.earlier_quick_chats.push(previous);
                }
            }
            if let Some(dir) = &dir {
                locations
                    .earlier_quick_chats
                    .retain(|earlier| earlier != dir);
            }
            locations.quick_chats = dir;
        })
    }

    pub(crate) fn set_voice_dir(&self, dir: Option<PathBuf>) -> Result<()> {
        self.change_state(|state| {
            state.locations.voice = dir;
            state.locations.voice_moving = None;
        })
    }

    /// Records the voice folder a move put the files in, together with what is left to do.
    pub(crate) fn commit_voice_move(
        &self,
        dir: Option<PathBuf>,
        left: crate::locations::FolderMove,
    ) -> Result<()> {
        self.change_state(|state| {
            state.locations.voice = dir;
            state.locations.voice_moving = Some(left);
        })
    }

    pub(crate) fn set_voice_moving(
        &self,
        moving: Option<crate::locations::FolderMove>,
    ) -> Result<()> {
        self.change_state(|state| state.locations.voice_moving = moving)
    }

    pub fn create_scratch_dir(&self, title: &str) -> Result<PathBuf> {
        let root = self.scratch_root()?;
        let date = utc_date(now());
        let slug = scratch_slug(title);
        for _ in 0..8 {
            let suffix = secret(3)?;
            let name = if slug.is_empty() {
                format!("{date}-{suffix}")
            } else {
                format!("{date}-{slug}-{suffix}")
            };
            let dir = root.join(name);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    tighten(&dir).map_err(internal)?;
                    return Ok(crate::files::normalize(&dir));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(internal(error)),
            }
        }
        Err(internal("Could not allocate a unique scratch directory"))
    }

    pub(crate) fn new_local_session(&self) -> Result<String> {
        let token = secret(32)?;
        self.change_state(|state| {
            if state.local_session_hashes.len() >= 64 {
                state.local_session_hashes.remove(0);
            }
            state.local_session_hashes.push(device_token_hash(&token));
        })?;
        Ok(token)
    }

    pub(crate) fn check_local_session_hash(&self, hash: &str) -> bool {
        self.read_state(|state| {
            state
                .local_session_hashes
                .iter()
                .any(|stored| equal(stored, hash))
        })
    }

    pub(crate) fn read_state<T>(&self, action: impl FnOnce(&State) -> T) -> T {
        action(&self.state.lock().unwrap())
    }

    pub(crate) fn prefs(&self, device_id: &str) -> serde_json::Value {
        self.read_state(|state| state.prefs.get(device_id).cloned().unwrap_or_default())
    }

    pub(crate) fn change_state<T>(&self, action: impl FnOnce(&mut State) -> T) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        let mut next = state.clone();
        let result = action(&mut next);
        write(&self.root.join("state.json"), &next)?;
        *state = next;
        Ok(result)
    }

    pub(crate) fn update_settings<T>(
        &self,
        patch: serde_json::Value,
        validate: impl FnOnce(&Settings, &Settings) -> Result<T>,
    ) -> Result<(Settings, T)> {
        let mut settings = self.settings.lock().unwrap();
        let mut value = serde_json::to_value(&*settings).map_err(internal)?;
        let patched_mode = patch
            .get("notifications")
            .and_then(|value| value.get("mode"))
            .is_some();
        let patched_legacy = patch.get("notificationsEnabled").is_some();
        let patch = custom_agents_by_id(&settings, patch);
        merge(&mut value, patch);
        let mut next: Settings = serde_json::from_value(value)
            .map_err(|error| crate::bad_request(format!("Invalid settings: {error}")))?;
        crate::voice::fold_legacy_terms(&mut next.voice);
        if patched_mode {
            next.notifications_enabled = next.notifications.mode != NotificationMode::Off;
        } else if patched_legacy {
            if !next.notifications_enabled {
                next.notifications.mode = NotificationMode::Off;
            } else if next.notifications.mode == NotificationMode::Off {
                next.notifications.mode = NotificationMode::Notifications;
            }
        }
        let validated = validate(&settings, &next)?;
        write(&self.root.join("config.json"), &next)?;
        *settings = next.clone();
        Ok((next, validated))
    }

    pub(crate) fn read_raw(&self, thread_id: &str) -> Result<Vec<RawEntry>> {
        let path = self.raw_path(thread_id);
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(internal(error)),
        };
        BufReader::new(file)
            .lines()
            .map(|line| serde_json::from_str(&line.map_err(internal)?).map_err(internal))
            .collect()
    }

    pub fn write_raw(&self, thread_id: &str, entries: &[RawEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        atomic(&self.raw_path(thread_id), |file| {
            let mut writer = BufWriter::new(file);
            for entry in entries {
                serde_json::to_writer(&mut writer, entry)?;
                writer.write_all(b"\n")?;
            }
            writer.flush()
        })
    }

    fn raw_path(&self, thread_id: &str) -> PathBuf {
        self.root
            .join("raw")
            .join(format!("{:x}.jsonl", Sha256::digest(thread_id.as_bytes())))
    }

    fn thread_file(&self, folder: &str, thread_id: &str) -> PathBuf {
        self.root
            .join(folder)
            .join(format!("{:x}.json", Sha256::digest(thread_id.as_bytes())))
    }

    fn read_list<T: DeserializeOwned>(&self, folder: &str, thread_id: &str) -> Vec<T> {
        match read(&self.thread_file(folder, thread_id)) {
            Ok(list) => list.unwrap_or_default(),
            Err(error) => {
                self.log(&format!(
                    "Could not read the {folder} file of {thread_id}: {error}"
                ));
                Vec::new()
            }
        }
    }

    fn write_list<T: Serialize>(&self, folder: &str, thread_id: &str, list: &[T]) -> Result<()> {
        let path = self.thread_file(folder, thread_id);
        if list.is_empty() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(internal(error)),
                _ => Ok(()),
            };
        }
        write(&path, &list)
    }

    pub(crate) fn read_side_answers(&self, thread_id: &str) -> Vec<SideAnswer> {
        self.read_list("side", thread_id)
    }

    pub(crate) fn write_side_answers(&self, thread_id: &str, answers: &[SideAnswer]) -> Result<()> {
        self.write_list("side", thread_id, answers)
    }

    /// Messages the user sent that their agent has not taken yet.
    pub(crate) fn read_queue(&self, thread_id: &str) -> Vec<QueuedMessage> {
        self.read_list("queue", thread_id)
    }

    pub(crate) fn write_queue(&self, thread_id: &str, queue: &[QueuedMessage]) -> Result<()> {
        self.write_list("queue", thread_id, queue)
    }

    /// Keeps the wire logs of the last week within a total size, newest first.
    pub(crate) fn prune_raw(&self) {
        let Ok(entries) = fs::read_dir(self.root.join("raw")) else {
            return;
        };
        let mut files: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                metadata
                    .is_file()
                    .then(|| (metadata.modified().ok(), metadata.len(), entry.path()))
            })
            .collect();
        files.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
        let cutoff = SystemTime::now().checked_sub(RAW_KEEP);
        let mut total = 0;
        for (modified, len, path) in files {
            total += len;
            if total > RAW_TOTAL || modified.zip(cutoff).is_none_or(|(at, cutoff)| at < cutoff) {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub(crate) fn clear_diagnostics(&self) -> Result<()> {
        self.clear_raw()?;
        let _guard = self.log_lock.lock().unwrap();
        for name in ["logs/core.log", "logs/core.log.1"] {
            match fs::remove_file(self.root.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(internal(e)),
            }
        }
        Ok(())
    }

    fn clear_raw(&self) -> Result<()> {
        let entries = match fs::read_dir(self.root.join("raw")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(internal(e)),
        };
        for entry in entries {
            let entry = entry.map_err(internal)?;
            match fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(internal(error)),
            }
        }
        Ok(())
    }

    /// Drops what Verre kept about sessions that no longer exist in their agent's own store.
    pub(crate) fn forget_threads(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            if let Err(error) = self.write_side_answers(id, &[]) {
                self.log(&format!("Could not remove side answers: {error}"));
            }
            if let Err(error) = self.write_queue(id, &[]) {
                self.log(&format!("Could not remove queued messages: {error}"));
            }
            match fs::remove_file(self.raw_path(id)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => self.log(&format!("Could not remove a wire log: {error}")),
            }
        }
        if !self.read_state(|state| ids.iter().any(|id| state.threads.contains_key(id))) {
            return Ok(());
        }
        self.change_state(|state| {
            for id in ids {
                state.threads.remove(id);
            }
        })
    }

    /// Appends one line. When the log reaches its size limit it becomes `core.log.1`, replacing
    /// the previous one, so at most two windows are kept and a line costs one small write.
    pub(crate) fn log(&self, message: &str) {
        const LIMIT: u64 = 256 * 1024;
        let _guard = self.log_lock.lock().unwrap();
        let path = self.root.join("logs/core.log");
        if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= LIMIT) {
            let _ = fs::rename(&path, self.root.join("logs/core.log.1"));
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut file) = options.open(&path) {
            let _ = file.write_all(format!("{} {message}\n", now()).as_bytes());
        }
    }
}

struct DirectoryLock {
    _file: File,
}

#[cfg(unix)]
impl Drop for DirectoryLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn directory_lock(root: &Path) -> Result<DirectoryLock> {
    let path = root.join("core.lock");
    match lock_file(&path) {
        Ok(file) => Ok(DirectoryLock { _file: file }),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(AgentError::new(
            ErrorCode::Busy,
            format!(
                "Verre is already using {}. Close the other instance or set VERRE_HOME to a separate directory.",
                crate::files::normalize(root).display()
            ),
        )),
        Err(error) => Err(internal(format!(
            "Could not lock the Verre data directory {}: {error}",
            crate::files::normalize(root).display()
        ))),
    }
}

#[cfg(unix)]
fn lock_file(path: &Path) -> io::Result<File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid lock file",
        ));
    }
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(windows)]
fn lock_file(path: &Path) -> io::Result<File> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::{
        Foundation::ERROR_LOCK_VIOLATION,
        Storage::FileSystem::{
            LockFileEx, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        },
        System::IO::OVERLAPPED,
    };

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid lock file",
        ));
    }
    let mut operation = OVERLAPPED::default();
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut operation,
        )
    };
    if locked != 0 {
        return Ok(file);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Err(error)
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(unix)]
fn tighten(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            tighten(&entry?.path())?;
        }
    } else if metadata.is_file() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub(crate) fn secret(size: usize) -> Result<String> {
    let mut bytes = vec![0; size];
    getrandom::fill(&mut bytes).map_err(internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn equal(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

pub(crate) fn device_token_hash(token: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(token.as_bytes()))
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map(Some)
            .map_err(|error| internal(format!("{}: {error}", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(internal(error)),
    }
}

fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    atomic(path, |file| {
        serde_json::to_writer_pretty(&mut *file, value)?;
        file.write_all(b"\n")
    })
}

pub(crate) fn atomic(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> Result<()> {
    let save = || {
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        write(tmp.as_file_mut())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    };
    save().map_err(|error: io::Error| save_error(path, &error))
}

fn save_error(path: &Path, error: &io::Error) -> AgentError {
    use io::ErrorKind::{PermissionDenied, QuotaExceeded, ReadOnlyFilesystem, StorageFull};
    let code = match error.kind() {
        StorageFull | QuotaExceeded => ErrorCode::DiskFull,
        PermissionDenied | ReadOnlyFilesystem => ErrorCode::SaveFailed,
        _ => ErrorCode::Internal,
    };
    AgentError::new(
        code,
        format!(
            "Could not save {}: {error}",
            crate::files::normalize(path).display()
        ),
    )
}

/// Reads `config.json` as far as it can be used: a setting Verre cannot read is left out rather
/// than keeping it from starting, and the file as it was found stays next to it. The flag says
/// whether the file has the `notifications` setting of today's versions.
#[allow(clippy::type_complexity)]
fn read_config(path: &Path) -> Result<(Option<(Settings, bool)>, Option<SettingsProblem>)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => return Err(internal(format!("{}: {error}", path.display()))),
    };
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let raw = serde_json::from_slice::<serde_json::Value>(text)
        .ok()
        .filter(serde_json::Value::is_object);
    let unreadable = raw.is_none();
    let mut fields = Vec::new();
    let usable = raw.and_then(|raw| {
        let fits = |value: &serde_json::Value| Settings::deserialize(value).is_ok();
        keep_usable(&raw, "", &fits, &mut fields)
    });
    let (settings, has_notifications) = match usable {
        Some(raw) => (
            Settings::deserialize(&raw).map_err(internal)?,
            raw.get("notifications").is_some(),
        ),
        None => (Settings::default(), true),
    };
    let problem = (unreadable || !fields.is_empty()).then(|| {
        let backup = path.with_file_name("config.invalid.json");
        let copied = atomic(&backup, |file| file.write_all(&bytes)).is_ok();
        SettingsProblem {
            fields,
            backup: copied.then(|| {
                crate::files::normalize(&backup)
                    .to_string_lossy()
                    .into_owned()
            }),
        }
    });
    Ok((Some((settings, has_notifications)), problem))
}

/// The part of `value` that `fits` accepts, with the paths of what was left out in `dropped`.
/// `None` when nothing of it can stay.
fn keep_usable(
    value: &serde_json::Value,
    path: &str,
    fits: &dyn Fn(&serde_json::Value) -> bool,
    dropped: &mut Vec<String>,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    if fits(value) {
        return Some(value.clone());
    }
    let below = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    };
    match value {
        Value::Object(fields) => {
            if !fits(&Value::Object(Default::default())) {
                // Some field is required, so the others are only judged together.
                return fields.keys().find_map(|key| {
                    let mut rest = fields.clone();
                    rest.remove(key);
                    let rest = Value::Object(rest);
                    fits(&rest).then(|| {
                        dropped.push(below(key));
                        rest
                    })
                });
            }
            let mut kept = serde_json::Map::new();
            for (key, child) in fields {
                let with = |child: &Value| {
                    let mut next = kept.clone();
                    next.insert(key.clone(), child.clone());
                    fits(&Value::Object(next))
                };
                match keep_usable(child, &below(key), &with, dropped) {
                    Some(child) => {
                        kept.insert(key.clone(), child);
                    }
                    None => dropped.push(below(key)),
                }
            }
            Some(Value::Object(kept))
        }
        Value::Array(items) => {
            if !fits(&Value::Array(Vec::new())) {
                return None;
            }
            let mut kept = Vec::new();
            for (index, child) in items.iter().enumerate() {
                let with = |child: &Value| {
                    let mut next = kept.clone();
                    next.push(child.clone());
                    fits(&Value::Array(next))
                };
                let key = below(&index.to_string());
                match keep_usable(child, &key, &with, dropped) {
                    Some(child) => kept.push(child),
                    None => dropped.push(key),
                }
            }
            Some(Value::Array(kept))
        }
        _ => None,
    }
}

/// `customAcpAgents` may be patched by id, `{"<id>": {...} | null}`, so two windows that each
/// change one agent do not undo each other. An entry replaces the agent as a whole.
fn custom_agents_by_id(settings: &Settings, mut patch: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    let Some(field) = patch.get_mut("customAcpAgents") else {
        return patch;
    };
    let Value::Object(changes) = field else {
        return patch;
    };
    let mut agents: Vec<Value> = settings
        .custom_acp_agents
        .iter()
        .filter_map(|agent| serde_json::to_value(agent).ok())
        .collect();
    for (id, mut change) in std::mem::take(changes) {
        let at = agents.iter().position(|agent| agent["id"] == id.as_str());
        if let Value::Object(agent) = &mut change {
            agent.insert("id".into(), id.into());
        }
        match (at, change.is_null()) {
            (Some(at), true) => {
                agents.remove(at);
            }
            (Some(at), false) => agents[at] = change,
            (None, true) => {}
            (None, false) => agents.push(change),
        }
    }
    *field = Value::Array(agents);
    patch
}

fn merge(target: &mut serde_json::Value, patch: serde_json::Value) {
    use serde_json::Value;
    if let Value::Object(fields) = patch {
        if !target.is_object() {
            *target = Value::Object(Default::default());
        }
        let target = target.as_object_mut().unwrap();
        for (key, value) in fields {
            if value.is_null() {
                target.remove(&key);
            } else {
                merge(target.entry(key).or_insert(Value::Null), value);
            }
        }
    } else {
        *target = patch;
    }
}

fn utc_date(millis: i64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm).
    let z = millis.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether a folder name is one `create_scratch_dir` gives.
pub(crate) fn is_scratch_name(name: &str) -> bool {
    let digits = |part: &str, len: usize| {
        part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let mut parts = name.split('-');
    let dated = [4, 2, 2]
        .iter()
        .all(|len| parts.next().is_some_and(|part| digits(part, *len)));
    dated
        && parts.next_back().is_some_and(|suffix| {
            suffix.len() == 6
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn scratch_slug(title: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            if dash && !out.is_empty() && out.len() < 24 {
                out.push('-');
            }
            dash = false;
            if out.len() >= 24 {
                break;
            }
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() {
            dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

#[cfg(test)]
#[test]
fn data_directory_has_one_owner_until_closed() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(".verre");
    let user_home = parent.path().to_owned();
    let first = Home::open(root.clone(), user_home.clone()).unwrap();
    #[cfg(unix)]
    let _inherited_handle = first._directory_lock._file.try_clone().unwrap();
    let second = Home::open(root.join("."), user_home.clone());
    assert!(matches!(second, Err(error) if error.code == ErrorCode::Busy));
    let other = Home::open(parent.path().join("parallel"), user_home.clone()).unwrap();

    first
        .change_state(|state| {
            state.projects.entry("first".into()).or_default().added = true;
            state.threads.entry("thread".into()).or_default().pinned = Some(true);
        })
        .unwrap();
    drop(first);
    let next = Home::open(root, user_home).unwrap();
    next.change_state(|state| {
        state.projects.entry("second".into()).or_default().added = true;
    })
    .unwrap();
    assert!(next.read_state(|state| state.projects["first"].added
        && state.projects["second"].added
        && state.threads["thread"].pinned == Some(true)));
    assert!(other.read_state(|state| state.projects.is_empty()));
}

#[cfg(test)]
#[test]
fn a_bad_setting_is_left_out_and_the_file_kept() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(".verre");
    let open = || Home::open(root.clone(), parent.path().into()).unwrap();
    drop(open());
    let config = root.join("config.json");
    let backup = root.join("config.invalid.json");
    assert!(!backup.exists());

    let edited = r#"{
        "idleReleaseMinutes": "soon", "autoTitle": true,
        "notifications": {"mode": "loud", "sound": "classic"},
        "customAcpAgents": [
            {"id": "a", "name": "A", "command": "a"},
            {"id": "b", "name": "B", "command": "b", "args": 3},
            {"name": "C"}
        ]
    }"#;
    fs::write(&config, edited).unwrap();
    let home = open();
    let settings = home.settings();
    let problem = home.settings_problem().unwrap();
    assert_eq!(
        problem.fields,
        [
            "idleReleaseMinutes",
            "notifications.mode",
            "customAcpAgents.1.args",
            "customAcpAgents.2"
        ]
    );
    assert!(settings.auto_title);
    assert_eq!(
        settings.idle_release_minutes,
        Settings::default().idle_release_minutes
    );
    let ids: Vec<_> = settings
        .custom_acp_agents
        .iter()
        .map(|a| a.id.as_str())
        .collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(fs::read_to_string(&config).unwrap(), edited);
    assert_eq!(fs::read_to_string(&backup).unwrap(), edited);
    home.update_settings(serde_json::json!({"autoTitle": false}), |_, _| Ok(()))
        .unwrap();
    drop(home);

    assert!(open().settings_problem().is_none());
    for broken in ["{\"autoTitle\": true,", "[]", ""] {
        fs::write(&config, broken).unwrap();
        let home = open();
        assert_eq!(
            home.settings_problem().unwrap().fields,
            Vec::<String>::new()
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), broken);
    }
    fs::write(&config, "\u{feff}{\"autoTitle\": true}").unwrap();
    let home = open();
    assert!(home.settings().auto_title && home.settings_problem().is_none());
}

#[cfg(test)]
#[test]
fn custom_agents_change_one_at_a_time() {
    use serde_json::json;
    let parent = tempfile::tempdir().unwrap();
    let home = Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
    let save = |patch: serde_json::Value| {
        let (settings, ()) = home
            .update_settings(json!({ "customAcpAgents": patch }), |_, _| Ok(()))
            .unwrap();
        settings
            .custom_acp_agents
            .iter()
            .map(|agent| format!("{}={}{}", agent.id, agent.command, agent.env.len()))
            .collect::<Vec<_>>()
    };
    let agent = |command: &str| json!({"name": "x", "command": command});
    save(json!({"a": {"name": "x", "command": "one", "env": {"K": "v"}}}));
    assert_eq!(save(json!({ "b": agent("two") })), ["a=one1", "b=two0"]);
    assert_eq!(save(json!({ "a": agent("three") })), ["a=three0", "b=two0"]);
    assert_eq!(save(json!({"a": null, "gone": null})), ["b=two0"]);
    assert_eq!(save(json!([])), Vec::<String>::new());
}

#[cfg(test)]
#[test]
fn a_save_says_when_the_disk_or_the_rights_are_the_reason() {
    let code = |kind: io::ErrorKind| save_error(Path::new("x"), &kind.into()).code;
    assert_eq!(code(io::ErrorKind::StorageFull), ErrorCode::DiskFull);
    assert_eq!(
        code(io::ErrorKind::ReadOnlyFilesystem),
        ErrorCode::SaveFailed
    );
    assert_eq!(code(io::ErrorKind::TimedOut), ErrorCode::Internal);
}

#[cfg(test)]
#[test]
fn scratch_dir_creates_isolated_folders_inside_verre_home() {
    assert_eq!(utc_date(0), "1970-01-01");
    assert_eq!(utc_date(1_795_520_000_000), "2026-11-24");
    assert_eq!(
        scratch_slug("Fix Google Drive sync!"),
        "fix-google-drive-sync"
    );
    assert_eq!(scratch_slug("我的云端硬盘空间不够"), "");

    let parent = tempfile::tempdir().unwrap();
    let home = Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
    let first = home.create_scratch_dir("Check disk usage").unwrap();
    let second = home.create_scratch_dir("中文快速对话").unwrap();
    let root = home.scratch_root().unwrap();
    assert!(first.is_dir());
    assert!(second.is_dir());
    assert_ne!(first, second);
    for dir in [&first, &second] {
        assert!(is_scratch_name(&dir.file_name().unwrap().to_string_lossy()));
    }
    for other in [
        "2026-11-24",
        "2026-11-24-notes",
        "photos-abc123",
        "2026-1-24-abc123",
    ] {
        assert!(!is_scratch_name(other), "{other}");
    }
    assert_eq!(first.parent(), Some(root.as_path()));
    assert_eq!(second.parent(), Some(root.as_path()));
    assert!(first
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .contains("-check-disk-usage-"));
}

#[cfg(all(test, unix))]
#[test]
fn tightens_existing_directory_and_creates_private_files() {
    use std::os::unix::fs::PermissionsExt;

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(".verre");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("config.json"), "{}").unwrap();
    fs::set_permissions(root.join("config.json"), fs::Permissions::from_mode(0o644)).unwrap();
    let home = Home::open(root.clone(), parent.path().into()).unwrap();
    let _index = crate::storage::Index::open(home.root()).unwrap();
    home.log("test");
    for name in ["", "raw", "logs", "side", "queue"] {
        assert_eq!(
            fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    for name in ["config.json", "state.json", "index.db", "logs/core.log"] {
        assert_eq!(
            fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn log_appends_and_keeps_two_windows() {
    let parent = tempfile::tempdir().unwrap();
    let home = Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
    let logs = home.root().join("logs");
    let line = "x".repeat(1000);
    for _ in 0..300 {
        home.log(&line);
    }
    let current = fs::metadata(logs.join("core.log")).unwrap().len();
    let previous = fs::metadata(logs.join("core.log.1")).unwrap().len();
    assert!((256 * 1024..258 * 1024).contains(&previous), "{previous}");
    assert!(current < 50 * 1024, "{current}");
    home.log("last line");
    let text = fs::read_to_string(logs.join("core.log")).unwrap();
    assert!(text.ends_with(" last line\n"));
    assert!(text
        .lines()
        .all(|line| line.ends_with('x') || line.ends_with("last line")));
}

#[test]
fn old_webview_profiles_go_and_everything_else_stays() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join(".verre");
    let home = Home::open(data.clone(), root.path().into()).unwrap();
    for file in [
        "webview/EBWebView/Cache/a",
        "webview-instances/preview/b",
        "attachments/kept",
    ] {
        let file = data.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "x").unwrap();
    }
    home.remove_webview_profiles();
    home.remove_webview_profiles();
    assert!(!data.join("webview").exists());
    assert!(!data.join("webview-instances").exists());
    assert!(data.join("attachments/kept").exists());
}

#[test]
fn windows_uninstaller_recognises_everything_in_the_data_directory() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(".verre");
    let home = Home::open(root.clone(), parent.path().into()).unwrap();
    home.change_state(|_| ()).unwrap();
    home.update_settings(serde_json::json!({}), |_, _| Ok(()))
        .unwrap();
    home.desktop_recovery(Some(serde_json::json!({}))).unwrap();
    home.log("line");
    fs::write(root.join("config.invalid.json"), "").unwrap();
    home.create_scratch_dir("Quick question").unwrap();
    fs::create_dir_all(home.voice_root().unwrap()).unwrap();
    assert!(crate::attachments::store(&home, "local", b"GIF89a")
        .unwrap()
        .is_ok());
    let _index = crate::storage::Index::open(&root).unwrap();
    let hooks = include_str!("../../../apps/desktop/src-tauri/windows/hooks.nsh");
    let mut names = Vec::new();
    for entry in fs::read_dir(&root).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            hooks.contains(&format!("$0 == \"{name}\"")),
            "{name} is missing from the uninstaller's list in hooks.nsh"
        );
        names.push(name);
    }
    for expected in [
        "core.lock",
        "config.json",
        "state.json",
        "desktop-recovery.json",
        "attachments",
        "index.db",
        "logs",
        "raw",
        "queue",
        "scratch",
        "side",
        "voice",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "{expected} was not created"
        );
    }
}

#[test]
fn the_window_placement_survives_a_restart() {
    let parent = tempfile::tempdir().unwrap();
    let open = || Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
    let placement = WindowPlacement {
        x: -2400.0,
        y: 60.0,
        width: 853.5,
        height: 640.0,
        maximized: true,
    };
    let home = open();
    assert_eq!(home.window(), None);
    home.set_window(placement.clone()).unwrap();
    drop(home);
    assert_eq!(open().window(), Some(placement));
}

#[test]
fn desktop_recovery_handles_roundtrip_and_corrupt_file() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join(".verre");
    let home = Home::open(root.clone(), parent.path().into()).unwrap();
    assert_eq!(home.desktop_recovery(None).unwrap(), None);
    let payload = serde_json::json!({ "threadId": "codex:t1", "drafts": { "codex:t1": { "text": "hello", "mentioned": [] } } });
    home.desktop_recovery(Some(payload.clone())).unwrap();
    assert_eq!(home.desktop_recovery(None).unwrap(), Some(payload));
    assert!(home
        .desktop_recovery(Some(serde_json::json!(["not", "an", "object"])))
        .is_err());
    fs::write(root.join("desktop-recovery.json"), "{corrupt").unwrap();
    assert_eq!(home.desktop_recovery(None).unwrap(), None);
    fs::write(root.join("desktop-recovery.json"), "[]").unwrap();
    assert_eq!(home.desktop_recovery(None).unwrap(), None);
}

#[test]
fn wire_logs_keep_the_last_week_within_their_total_and_go_with_their_session() {
    let parent = tempfile::tempdir().unwrap();
    let home = Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
    let entry = |text: &str| RawEntry {
        ts: 0,
        direction: verre_proto::RawDirection::Sent,
        text: text.into(),
    };
    let age = |id: &str, days: u64| {
        let file = File::options().write(true).open(home.raw_path(id)).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
            .unwrap();
    };
    home.write_raw("fresh", &[entry("fresh")]).unwrap();
    home.write_raw("stale", &[entry("stale")]).unwrap();
    age("stale", 8);
    let large = "x".repeat(usize::try_from(RAW_TOTAL / 2).unwrap());
    for (id, days) in [("newest", 1), ("middle", 2), ("oldest", 3)] {
        home.write_raw(id, &[entry(&large)]).unwrap();
        age(id, days);
    }
    home.prune_raw();
    for id in ["fresh", "newest"] {
        assert!(!home.read_raw(id).unwrap().is_empty(), "{id} was pruned");
    }
    for id in ["stale", "middle", "oldest"] {
        assert!(home.read_raw(id).unwrap().is_empty(), "{id} was kept");
    }

    let side = SideAnswer {
        id: "s1".into(),
        ts: 1,
        question: "Why?".into(),
        answer: "Because".into(),
    };
    for id in ["fresh", "other"] {
        home.write_side_answers(id, std::slice::from_ref(&side))
            .unwrap();
    }
    fs::write(home.thread_file("side", "broken"), "{").unwrap();
    assert!(home.read_side_answers("broken").is_empty());

    home.change_state(|state| {
        state.threads.entry("fresh".into()).or_default().title = Some("Kept".into());
        state.threads.entry("other".into()).or_default().pinned = Some(true);
    })
    .unwrap();
    home.forget_threads(&["fresh".into(), "unknown".into()])
        .unwrap();
    assert!(home.read_raw("fresh").unwrap().is_empty());
    assert!(!home.thread_file("side", "fresh").exists());
    assert!(home
        .read_state(|state| !state.threads.contains_key("fresh")
            && state.threads["other"].pinned == Some(true)));

    home.log("test");
    let root = home.root();
    let log = root.join("logs/core.log");
    assert!(log.exists());
    fs::copy(&log, root.join("logs/core.log.1")).unwrap();
    home.clear_diagnostics().unwrap();
    assert!(!log.exists());
    assert!(!root.join("logs/core.log.1").exists());
    assert!(home.read_raw("newest").unwrap().is_empty());
    assert_eq!(home.read_side_answers("other"), [side]);
    home.write_side_answers("other", &[]).unwrap();
    assert!(!home.thread_file("side", "other").exists());
}
