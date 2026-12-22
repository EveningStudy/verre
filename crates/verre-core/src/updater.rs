use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock, RwLock,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::{
    ErrorCode, ServerEvent, UpdateCheckResult, UpdateInstallParams, UpdateInstallResult,
};

use crate::{internal, now, Core};

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/EveningStudy/verre/releases/latest";
const RELEASE_BY_TAG_API: &str = "https://api.github.com/repos/EveningStudy/verre/releases/tags/v";
const RELEASES_PAGE: &str = "https://github.com/EveningStudy/verre/releases/latest";
const REPO_URL_PREFIX: &str = "https://github.com/EveningStudy/verre/";

pub type UpdateFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

pub type Publish = Arc<dyn Fn(ServerEvent) + Send + Sync>;
/// Asked once the update is downloaded and verified, right before anything is replaced or stopped.
/// `false` leaves the running version alone.
pub type Proceed = Arc<dyn Fn() -> bool + Send + Sync>;

pub trait UpdateDriver: Send + Sync {
    /// Whether this copy of Verre can replace itself with a newer release.
    fn can_install(&self) -> bool {
        false
    }

    fn check(&self) -> UpdateFuture<'_, UpdateCheckResult>;

    /// Starts installing the newest release in the background and reports through `publish`.
    /// `false` when there is nothing this copy can install itself.
    fn install(&self, _publish: Publish, _proceed: Proceed) -> UpdateFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
}

/// Reports one installation as `update.progress` events.
#[derive(Clone)]
pub struct Progress {
    publish: Publish,
    bytes: Arc<AtomicU64>,
    reported: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
}

impl Progress {
    pub fn start(publish: Publish) -> Self {
        let progress = Self {
            publish,
            bytes: Arc::default(),
            reported: Arc::default(),
            total: Arc::default(),
        };
        progress.stage("downloading");
        progress
    }

    pub fn received(&self, bytes: usize, total: Option<u64>) {
        let now = self.bytes.fetch_add(bytes as u64, Ordering::AcqRel) + bytes as u64;
        if let Some(total) = total {
            self.total.store(total, Ordering::Release);
        }
        if now - self.reported.load(Ordering::Acquire) >= 131_072 {
            self.reported.store(now, Ordering::Release);
            self.stage("downloading");
        }
    }

    pub fn installing(&self) {
        self.stage("installing");
    }

    pub fn restarting(&self) {
        self.stage("restarting");
    }

    pub fn failed(&self, message: String) {
        self.send("error", Some(message));
    }

    fn stage(&self, stage: &str) {
        self.send(stage, None);
    }

    fn send(&self, stage: &str, error: Option<String>) {
        let total = self.total.load(Ordering::Acquire);
        (self.publish)(ServerEvent::UpdateProgress {
            stage: stage.into(),
            downloaded_bytes: self.bytes.load(Ordering::Acquire),
            total_bytes: (total > 0).then_some(total),
            done: matches!(stage, "restarting" | "error"),
            error,
        });
    }
}

/// Lets one installation run at a time; released when the attempt ends.
pub struct Installing(Arc<AtomicBool>);

impl Installing {
    pub fn begin(flag: &Arc<AtomicBool>) -> Result<Self> {
        if flag.swap(true, Ordering::AcqRel) {
            return Err(AgentError::new(
                ErrorCode::Busy,
                "An update installation is already in progress",
            ));
        }
        Ok(Self(Arc::clone(flag)))
    }
}

impl Drop for Installing {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub struct GithubReleasesUpdater;

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: Option<String>,
    body: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

impl UpdateDriver for GithubReleasesUpdater {
    fn check(&self) -> UpdateFuture<'_, UpdateCheckResult> {
        Box::pin(check_github_latest())
    }
}

pub fn release_page(version: &str) -> String {
    format!(
        "{REPO_URL_PREFIX}releases/tag/v{}",
        normalize_version(version)
    )
}

pub async fn check_github_latest() -> Result<UpdateCheckResult> {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    let response = github_client()?
        .get(LATEST_RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Could not check for updates: {error}"),
            )
        })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(UpdateCheckResult {
            current_version: current,
            latest_version: None,
            available: false,
            can_auto_install: false,
            release_url: Some(RELEASES_PAGE.to_owned()),
            notes: None,
            published_at: None,
        });
    }
    if !response.status().is_success() {
        return Err(AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Update check returned HTTP {}", response.status()),
        ));
    }
    let release: GithubRelease = response.json().await.map_err(internal)?;
    if release.draft || release.prerelease {
        return Ok(UpdateCheckResult {
            current_version: current,
            latest_version: None,
            available: false,
            can_auto_install: false,
            release_url: Some(RELEASES_PAGE.to_owned()),
            notes: None,
            published_at: None,
        });
    }
    let latest = normalize_version(&release.tag_name).to_owned();
    let available = is_newer_version(&current, &latest);
    let release_url = release
        .html_url
        .filter(|url| url.starts_with(REPO_URL_PREFIX))
        .or_else(|| Some(RELEASES_PAGE.to_owned()));
    let notes = release.body.as_deref().and_then(release_highlights);
    Ok(UpdateCheckResult {
        current_version: current,
        latest_version: Some(latest),
        available,
        can_auto_install: false,
        release_url,
        notes,
        published_at: release.published_at,
    })
}

fn github_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("verre/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(internal)
}

/// The highlights of a published release, for updaters whose own feed carries no notes. Waits at
/// most a few seconds so an available update is never held up, and remembers the last answer.
pub async fn release_notes(version: &str) -> Option<String> {
    static CACHE: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);
    let version = normalize_version(version).to_owned();
    if let Some((cached, notes)) = CACHE.lock().unwrap().as_ref() {
        if *cached == version {
            return Some(notes.clone());
        }
    }
    let fetch = async {
        let response = github_client()
            .ok()?
            .get(format!("{RELEASE_BY_TAG_API}{version}"))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let release: GithubRelease = response.json().await.ok()?;
        release.body.as_deref().and_then(release_highlights)
    };
    let notes = tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .ok()
        .flatten()?;
    *CACHE.lock().unwrap() = Some((version, notes.clone()));
    Some(notes)
}

/// What a release changed, as Markdown: its "What's changed" (or "What's new", "Highlights",
/// "Changes") section, else everything before the download table. Collapsed `<details>`
/// blocks, nested download sections and "Full Changelog" lines are dropped; fenced code is
/// kept as written.
pub fn release_highlights(body: &str) -> Option<String> {
    struct Line<'a> {
        text: &'a str,
        heading: Option<(usize, String)>,
    }
    let heading = |line: &str| {
        let trimmed = line.trim_start();
        let level = trimmed.chars().take_while(|&c| c == '#').count();
        ((1..=6).contains(&level) && trimmed[level..].starts_with(' ')).then(|| {
            let title = trimmed[level..]
                .trim()
                .trim_matches('*')
                .trim()
                .to_lowercase();
            (level, title.replace(['\'', '’'], ""))
        })
    };
    let mut lines = Vec::new();
    let mut fence: Option<&str> = None;
    let mut details = false;
    for text in body.lines() {
        let trimmed = text.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            if !details {
                lines.push(Line {
                    text,
                    heading: None,
                });
            }
            continue;
        }
        let parsed = heading(text);
        if details {
            if trimmed.to_ascii_lowercase().contains("</details>") {
                details = false;
            } else if parsed.is_some() {
                details = false;
                lines.push(Line {
                    text,
                    heading: parsed,
                });
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = Some(&trimmed[..3]);
        } else if trimmed.to_ascii_lowercase().starts_with("<details") {
            details = !trimmed.to_ascii_lowercase().contains("</details>");
            continue;
        }
        lines.push(Line {
            text,
            heading: parsed,
        });
    }
    let is_downloads = |title: &str| {
        title.starts_with("download") || title.starts_with("install") || title == "assets"
    };
    let section = lines.iter().enumerate().find_map(|(index, line)| {
        line.heading
            .as_ref()
            .filter(|(_, title)| {
                matches!(
                    title.as_str(),
                    "whats changed" | "whats new" | "highlights" | "changes" | "changelog"
                )
            })
            .map(|(level, _)| (index, *level))
    });
    let (start, level) = section.map_or((0, 0), |(index, level)| (index + 1, level));
    let end = lines[start..]
        .iter()
        .position(|line| {
            line.heading
                .as_ref()
                .is_some_and(|(next, title)| (level > 0 && *next <= level) || is_downloads(title))
        })
        .map_or(lines.len(), |offset| start + offset);
    let notes = lines[start..end]
        .iter()
        .filter(|line| {
            let trimmed = line.text.trim();
            let plain = trimmed
                .trim_start_matches(['*', '_', ' ', '-'])
                .to_lowercase();
            !plain.starts_with("full changelog")
                && !(trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
        })
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join("\n");
    let notes = notes.trim();
    (!notes.is_empty()).then(|| notes.to_owned())
}

/// How long nobody may have asked Verre for anything before it updates itself: longer while a
/// window is on screen, because someone may be reading it.
const UNUSED_HIDDEN: Duration = Duration::from_secs(10 * 60);
const UNUSED_VISIBLE: Duration = Duration::from_secs(30 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const CHECK_AGAIN_AFTER_ERROR: Duration = Duration::from_secs(3600);
/// A restart that takes longer than this is no longer the update's own.
const RESTART_WITHIN_MS: i64 = 10 * 60 * 1000;

/// What an update's restart has to bring back.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Restart {
    at: i64,
    window_hidden: bool,
    remote: bool,
}

pub(crate) struct Updates {
    driver: RwLock<Arc<dyn UpdateDriver>>,
    /// Remote access was turned on from Settings and still is.
    pub(crate) remote_on: AtomicBool,
    restarted: OnceLock<Restart>,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            driver: RwLock::new(Arc::new(GithubReleasesUpdater)),
            remote_on: AtomicBool::new(false),
            restarted: OnceLock::new(),
        }
    }
}

impl Core {
    pub fn set_updater(&self, driver: Arc<dyn UpdateDriver>) {
        *self.updates.driver.write().unwrap() = driver;
    }

    pub(crate) fn updater(&self) -> Arc<dyn UpdateDriver> {
        self.updates.driver.read().unwrap().clone()
    }

    pub(crate) async fn check_update(&self, may_install: bool) -> Result<UpdateCheckResult> {
        let mut result = self.updater().check().await?;
        result.can_auto_install &= may_install;
        Ok(result)
    }

    pub(crate) async fn install_update(
        self: &Arc<Self>,
        params: UpdateInstallParams,
        remote_client: bool,
    ) -> Result<UpdateInstallResult> {
        let force = params.force.unwrap_or(false);
        if !force && self.sessions.has_active_work() {
            return Err(AgentError::new(
                ErrorCode::BackgroundWork,
                "Active sessions or background processes are still running",
            ));
        }
        let driver = self.updater();
        if driver.can_install() {
            let publisher = Arc::clone(self);
            let core = Arc::clone(self);
            let started = driver
                .install(
                    Arc::new(move |event| publisher.publish(event)),
                    Arc::new(move || force || !core.sessions.has_active_work()),
                )
                .await?;
            if started {
                return Ok(UpdateInstallResult {
                    restarting: true,
                    opened_external: false,
                });
            }
        }
        if remote_client {
            return Err(crate::bad_request(
                "This copy of Verre cannot update itself. Install the new version on that computer.",
            ));
        }
        let url = driver
            .check()
            .await?
            .release_url
            .unwrap_or_else(|| RELEASES_PAGE.to_owned());
        tokio::task::spawn_blocking(move || open::that(url))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        Ok(UpdateInstallResult {
            restarting: false,
            opened_external: true,
        })
    }

    /// Called right before a new version takes over, so it comes back the way this one was.
    pub fn expect_restart(&self, window_hidden: bool) {
        let restart = Restart {
            at: now(),
            window_hidden,
            remote: self.updates.remote_on.load(Ordering::Acquire),
        };
        if let Err(error) = self
            .home
            .change_state(|state| state.restart = Some(restart))
        {
            self.home
                .log(&format!("Could not prepare the restart: {error}"));
        }
    }

    pub fn cancel_restart(&self) {
        let _ = self.home.change_state(|state| state.restart = None);
    }

    pub(crate) fn finish_restart(&self) {
        if self.home.read_state(|state| state.restart.is_none()) {
            return;
        }
        let Ok(Some(restart)) = self.home.change_state(|state| state.restart.take()) else {
            return;
        };
        if (0..RESTART_WITHIN_MS).contains(&(now() - restart.at)) {
            self.home
                .log(&format!("Restarted as {}", env!("CARGO_PKG_VERSION")));
            let _ = self.updates.restarted.set(restart);
        }
    }

    /// Whether the window was hidden when an update restarted Verre, if one just did.
    pub fn window_hidden_before_update(&self) -> Option<bool> {
        Some(self.updates.restarted.get()?.window_hidden)
    }

    pub(crate) fn remote_on_before_update(&self) -> bool {
        self.updates
            .restarted
            .get()
            .is_some_and(|restart| restart.remote)
    }

    /// A restart now would interrupt nothing and nobody.
    fn unused(&self) -> bool {
        let limit = if self.presence.any_visible() {
            UNUSED_VISIBLE
        } else {
            UNUSED_HIDDEN
        };
        self.presence.unused_for() >= limit && self.sessions.settled()
    }

    pub(crate) async fn update_worker(self: Arc<Self>) {
        let mut next_check = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if Instant::now() < next_check
                || !self.home.settings().auto_update
                || !self.updater().can_install()
                || !self.unused()
            {
                continue;
            }
            next_check = Instant::now()
                + match self.auto_update().await {
                    Ok(()) => CHECK_EVERY,
                    Err(error) => {
                        self.home
                            .log(&format!("Automatic update failed: {}", error.message));
                        CHECK_AGAIN_AFTER_ERROR
                    }
                };
        }
    }

    /// Installs the newest release, each version at most once, so one that fails to install or
    /// does not come up as itself is not tried over and over.
    async fn auto_update(self: &Arc<Self>) -> Result<()> {
        let driver = self.updater();
        let check = driver.check().await?;
        let Some(version) = check
            .latest_version
            .filter(|_| check.available && check.can_auto_install)
        else {
            return Ok(());
        };
        if self
            .home
            .read_state(|state| state.update_tried.as_ref() == Some(&version))
        {
            return Ok(());
        }
        self.home.log(&format!(
            "Downloading {version} to install it automatically"
        ));
        let publisher = Arc::clone(self);
        let shown = AtomicBool::new(false);
        let publish = move |event: ServerEvent| {
            let ServerEvent::UpdateProgress { stage, error, .. } = &event else {
                return;
            };
            if let Some(error) = error {
                publisher
                    .home
                    .log(&format!("Automatic update stopped: {error}"));
            }
            // Clients hear about it only once Verre is about to restart.
            if stage == "installing" {
                shown.store(true, Ordering::Release);
            }
            if shown.load(Ordering::Acquire) {
                publisher.publish(event);
            }
        };
        let core = Arc::clone(self);
        let proceed = move || {
            core.home.settings().auto_update
                && core.unused()
                && core
                    .home
                    .change_state(|state| state.update_tried = Some(version.clone()))
                    .is_ok()
        };
        driver
            .install(Arc::new(publish), Arc::new(proceed))
            .await
            .map(|_| ())
    }
}

pub fn normalize_version(version: &str) -> &str {
    version.trim().trim_start_matches(['v', 'V'])
}

#[derive(PartialEq, Eq)]
struct SemVer<'a> {
    core: (u64, u64, u64),
    pre: Option<&'a str>,
}

fn parse_semver(raw: &str) -> Option<SemVer<'_>> {
    let stripped = normalize_version(raw).split('+').next()?;
    let (core_str, pre) = match stripped.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some((_, _)) => return None,
        None => (stripped, None),
    };
    let mut parts = core_str.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        core: (major, minor, patch),
        pre,
    })
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    if cand.core != cur.core {
        return cand.core > cur.core;
    }
    match (cur.pre, cand.pre) {
        (None, None) => false,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(a), Some(b)) => compare_prerelease(b, a).is_gt(),
    }
}

fn compare_prerelease(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let mut left_parts = left.split('.');
    let mut right_parts = right.split('.');
    loop {
        match (left_parts.next(), right_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) => {
                let ord = match (l.parse::<u64>(), r.parse::<u64>()) {
                    (Ok(ln), Ok(rn)) => ln.cmp(&rn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => l.cmp(r),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use verre_proto::{rpc::SettingsUpdateParams, ThreadStatus};

    use super::*;
    use crate::{home::Home, registry::Registry};

    #[derive(Default)]
    struct StubUpdater {
        installs: AtomicU64,
        busy_after_download: Option<Arc<dyn Fn() + Send + Sync>>,
        manual_only: bool,
    }

    impl UpdateDriver for StubUpdater {
        fn can_install(&self) -> bool {
            !self.manual_only
        }

        fn check(&self) -> UpdateFuture<'_, UpdateCheckResult> {
            Box::pin(async {
                Ok(UpdateCheckResult {
                    current_version: "0.3.0".into(),
                    latest_version: Some("0.3.1".into()),
                    available: true,
                    can_auto_install: true,
                    release_url: None,
                    notes: None,
                    published_at: None,
                })
            })
        }

        fn install(&self, publish: Publish, proceed: Proceed) -> UpdateFuture<'_, bool> {
            Box::pin(async move {
                let progress = Progress::start(publish);
                if let Some(busy) = &self.busy_after_download {
                    busy();
                }
                if proceed() {
                    self.installs.fetch_add(1, Ordering::AcqRel);
                    progress.installing();
                } else {
                    progress.failed("busy".into());
                }
                Ok(true)
            })
        }
    }

    fn core() -> (tempfile::TempDir, Arc<Core>) {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        (root, Core::new(home, Registry::default()))
    }

    async fn turn_on(core: &Arc<Core>) {
        core.update_settings(SettingsUpdateParams {
            patch: serde_json::json!({"autoUpdate": true}),
        })
        .await
        .unwrap();
    }

    async fn minutes(count: u64) {
        for _ in 0..count {
            tokio::time::advance(Duration::from_secs(60)).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }
    }

    #[tokio::test]
    async fn install_update_blocks_active_work_unless_forced() {
        let (_root, core) = core();
        core.set_updater(Arc::new(StubUpdater::default()));
        let install = |force| core.install_update(UpdateInstallParams { force }, false);
        assert!(install(None).await.unwrap().restarting);

        core.sessions
            .insert_test_status(&core, "t-run", ThreadStatus::Running);
        let blocked = install(None).await.unwrap_err();
        assert_eq!(blocked.code, ErrorCode::BackgroundWork);
        assert!(install(Some(true)).await.unwrap().restarting);
    }

    #[tokio::test]
    async fn work_that_starts_during_the_download_stops_a_manual_update() {
        let (_root, core) = core();
        let weak = Arc::downgrade(&core);
        let driver = Arc::new(StubUpdater {
            busy_after_download: Some(Arc::new(move || {
                let core = weak.upgrade().unwrap();
                core.sessions
                    .insert_test_status(&core, "t-run", ThreadStatus::Running);
            })),
            ..StubUpdater::default()
        });
        core.set_updater(driver.clone());
        core.install_update(UpdateInstallParams::default(), false)
            .await
            .unwrap();
        assert_eq!(driver.installs.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn a_remote_client_never_opens_a_browser_on_the_host() {
        let (_root, core) = core();
        core.set_updater(Arc::new(StubUpdater {
            manual_only: true,
            ..StubUpdater::default()
        }));
        let refused = core
            .install_update(UpdateInstallParams::default(), true)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::BadRequest);
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_updates_wait_for_the_switch_and_a_quiet_moment_and_try_once() {
        let (_root, core) = core();
        let driver = Arc::new(StubUpdater::default());
        core.set_updater(driver.clone());
        let installs = || driver.installs.load(Ordering::Acquire);
        let worker = tokio::spawn(core.clone().update_worker());
        minutes(60).await;
        assert_eq!(installs(), 0, "off by default");

        turn_on(&core).await;
        core.sessions
            .insert_test_status(&core, "t-run", ThreadStatus::Running);
        minutes(5).await;
        assert_eq!(installs(), 0, "never while something runs");

        core.sessions
            .insert_test_status(&core, "t-run", ThreadStatus::Idle);
        core.presence.used();
        minutes(9).await;
        assert_eq!(installs(), 0, "someone just used it");
        minutes(2).await;
        assert_eq!(installs(), 1);
        minutes(24 * 60).await;
        assert_eq!(installs(), 1, "the same version is not tried again");
        worker.abort();
    }

    #[test]
    fn a_restart_marker_is_used_once_and_expires() {
        let (root, core) = core();
        core.updates.remote_on.store(true, Ordering::Release);
        core.expect_restart(true);
        core.finish_restart();
        assert_eq!(core.window_hidden_before_update(), Some(true));
        assert!(core.remote_on_before_update());
        assert!(core.home.read_state(|state| state.restart.is_none()));
        drop(core);

        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        core.expect_restart(true);
        core.home
            .change_state(|state| {
                state.restart.as_mut().unwrap().at -= RESTART_WITHIN_MS;
            })
            .unwrap();
        core.finish_restart();
        assert_eq!(core.window_hidden_before_update(), None);
        assert!(!core.remote_on_before_update());
    }

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.3.0", "0.3.1"));
        assert!(is_newer_version("0.3.0", "v0.4.0"));
        assert!(is_newer_version("0.3.0-rc.1", "0.3.0"));
        assert!(is_newer_version("0.3.0-beta.2", "0.3.0-beta.10"));
        assert!(!is_newer_version("0.3.0", "0.3.0"));
        assert!(!is_newer_version("0.3.0", "v0.3.0"));
        assert!(!is_newer_version("0.3.0", "0.3.0-rc.1"));
        assert!(!is_newer_version("0.3.1", "0.3.0"));
        assert!(!is_newer_version("0.3.0", "not-a-version"));
    }

    #[test]
    fn release_highlights_keep_the_changes_and_drop_downloads() {
        let published = "## What's changed\n\n- Keep the timeline pinned.\n- Add **find** in `thread`.\n\n## Downloads\n\n| Platform | Download |\n|---|---|\n| **Windows** | [setup.exe](https://example.com) |\n\n<details>\n<summary>CLI</summary>\n\n- **Windows CLI:** [cli.exe](https://example.com)\n\n</details>\n";
        assert_eq!(
            release_highlights(published).as_deref(),
            Some("- Keep the timeline pinned.\n- Add **find** in `thread`.")
        );
        let nested = "Intro line.\n\n## What’s New\n### Search\n- Prefix matching.\n### Links\n- Open on click.\n\n**Full Changelog**: https://github.com/o/r/compare/v1...v2\n## Downloads\n- file";
        assert_eq!(
            release_highlights(nested).as_deref(),
            Some("### Search\n- Prefix matching.\n### Links\n- Open on click.")
        );
        assert_eq!(
            release_highlights("Fixed a crash.\n\n## Downloads\n| a | b |").as_deref(),
            Some("Fixed a crash.")
        );
        assert_eq!(
            release_highlights("## Downloads\n| a | b |\n<details>x</details>"),
            None
        );
        assert_eq!(release_highlights("   "), None);
        assert_eq!(
            release_highlights("#hashtag stays\n- item").as_deref(),
            Some("#hashtag stays\n- item")
        );
        let tricky = "## What's new\r\n- Run it:\r\n```sh\r\n# example\r\necho '<details>'\r\n```\r\n- See https://github.com/o/r/compare/a...b for the diff.\r\n### Downloads\r\n- setup.exe\r\n## Other\r\n- skipped";
        assert_eq!(
            release_highlights(tricky).as_deref(),
            Some("- Run it:\n```sh\n# example\necho '<details>'\n```\n- See https://github.com/o/r/compare/a...b for the diff.")
        );
        assert_eq!(
            release_highlights(
                "## Highlights\n- one\n<details>\n<summary>more</summary>\n- hidden\n## Downloads"
            )
            .as_deref(),
            Some("- one")
        );
        let unfilled =
            "## What's changed\n\n<!-- List the user-visible changes here. -->\n\n## Downloads\n| a | b |";
        assert_eq!(release_highlights(unfilled), None);
    }
}
