use std::{
    sync::{atomic::AtomicBool, Arc, Weak},
    time::Duration,
};

use tauri::{AppHandle, Manager, Url};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Mutex;
use verre_agent_api::{AgentError, Result};
use verre_core::{
    updater::{
        check_github_latest, release_highlights, release_notes, release_page, Installing, Proceed,
        Progress, Publish, UpdateDriver, UpdateFuture,
    },
    Core,
};
use verre_proto::rpc::{ErrorCode, UpdateCheckResult};

use crate::CoreShutdown;

const UPDATER_ENDPOINT: &str =
    "https://github.com/EveningStudy/verre/releases/latest/download/latest.json";
const UPDATER_PUBKEY: Option<&str> = option_env!("VERRE_UPDATER_PUBKEY");

pub struct DesktopUpdater {
    app: AppHandle,
    core: Weak<Core>,
    pending: Mutex<Option<Update>>,
    installing: Arc<AtomicBool>,
}

impl DesktopUpdater {
    pub fn new(app: AppHandle, core: Weak<Core>) -> Self {
        Self {
            app,
            core,
            pending: Mutex::new(None),
            installing: Arc::default(),
        }
    }

    fn configured_pubkey() -> Option<&'static str> {
        UPDATER_PUBKEY.map(str::trim).filter(|key| !key.is_empty())
    }

    /// The newest release in the signed feed, if it is newer than this one.
    async fn latest(&self) -> Result<Option<Update>> {
        let unavailable = |error: tauri_plugin_updater::Error| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Could not get the update: {error}"),
            )
        };
        let endpoint = Url::parse(UPDATER_ENDPOINT)
            .map_err(|error| AgentError::new(ErrorCode::Internal, error.to_string()))?;
        self.app
            .updater_builder()
            .pubkey(Self::configured_pubkey().unwrap_or_default())
            .endpoints(vec![endpoint])
            .and_then(|builder| builder.build())
            .map_err(unavailable)?
            .check()
            .await
            .map_err(unavailable)
    }
}

impl UpdateDriver for DesktopUpdater {
    /// The Linux release feed carries the AppImage, which cannot replace a .deb install.
    fn can_install(&self) -> bool {
        Self::configured_pubkey().is_some()
            && (!cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some())
    }

    fn check(&self) -> UpdateFuture<'_, UpdateCheckResult> {
        Box::pin(async move {
            *self.pending.lock().await = None;
            if !self.can_install() {
                return check_github_latest().await;
            }
            let Ok(latest) = self.latest().await else {
                return check_github_latest().await;
            };
            let current_version = env!("CARGO_PKG_VERSION").to_owned();
            let Some(update) = latest else {
                return Ok(UpdateCheckResult {
                    latest_version: Some(current_version.clone()),
                    release_url: Some(release_page(&current_version)),
                    current_version,
                    available: false,
                    can_auto_install: false,
                    notes: None,
                    published_at: None,
                });
            };
            let version = update.version.clone();
            let notes = match update.body.as_deref().and_then(release_highlights) {
                Some(notes) => Some(notes),
                None => release_notes(&version).await,
            };
            let published_at = update.date.map(|date| date.to_string());
            *self.pending.lock().await = Some(update);
            Ok(UpdateCheckResult {
                current_version,
                release_url: Some(release_page(&version)),
                latest_version: Some(version),
                available: true,
                can_auto_install: true,
                notes,
                published_at,
            })
        })
    }

    fn install(&self, publish: Publish, proceed: Proceed) -> UpdateFuture<'_, bool> {
        Box::pin(async move {
            let installing = Installing::begin(&self.installing)?;
            let pending = self.pending.lock().await.take();
            let update = match pending {
                Some(update) => update,
                None => match self.latest().await? {
                    Some(update) => update,
                    None => return Ok(false),
                },
            };
            let app = self.app.clone();
            let core = self.core.clone();
            tauri::async_runtime::spawn(async move {
                let progress = Progress::start(publish);
                match install(&app, &core, update, &progress, proceed).await {
                    Ok(()) => {
                        std::mem::forget(installing);
                        app.restart();
                    }
                    Err(message) => progress.failed(message),
                }
            });
            Ok(true)
        })
    }
}

async fn install(
    app: &AppHandle,
    core: &Weak<Core>,
    update: Update,
    progress: &Progress,
    proceed: Proceed,
) -> std::result::Result<(), String> {
    let received = progress.clone();
    let bytes = update
        .download(move |chunk, total| received.received(chunk, total), || {})
        .await
        .map_err(|error| format!("Update download failed: {error}"))?;
    if !proceed() {
        return Err(
            "Work started while the update was downloading. Install it again when it is done."
                .into(),
        );
    }
    progress.installing();
    let core = core.upgrade();
    if let Some(core) = &core {
        // On Windows the installer ends this process, so everything is settled before it starts.
        core.expect_restart(window_hidden(app));
        let _ = tokio::time::timeout(Duration::from_secs(5), core.prepare_for_update()).await;
    }
    let installed = tokio::task::spawn_blocking(move || update.install(&bytes)).await;
    if let Err(error) = installed
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()))
    {
        if let Some(core) = &core {
            core.cancel_restart();
        }
        return Err(format!("Update installation failed: {error}"));
    }
    drop(core);
    progress.restarting();
    tokio::time::sleep(Duration::from_millis(200)).await;
    if let Some(state) = app.try_state::<CoreShutdown>() {
        let shutdown = state.0.lock().unwrap().take();
        if let Some(shutdown) = shutdown {
            let _ = tokio::time::timeout(Duration::from_secs(3), shutdown.stop()).await;
        }
    }
    Ok(())
}

/// Whether Verre is only in the tray: no window of it, including those of other hosts, is shown.
fn window_hidden(app: &AppHandle) -> bool {
    app.webview_windows()
        .values()
        .all(|window| matches!(window.is_visible(), Ok(false)))
}
