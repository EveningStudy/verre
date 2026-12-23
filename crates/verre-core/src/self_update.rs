//! Replaces the standalone Linux binary with a newer signed release and restarts into it, for
//! installs without the desktop app, such as a server.

use std::{
    collections::HashMap,
    ffi::{CString, OsString},
    io::Write,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Weak},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use tokio::sync::watch;
use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::{ErrorCode, UpdateCheckResult};

use crate::{
    internal,
    updater::{
        check_github_latest, is_newer_version, normalize_version, release_notes, release_page,
        Installing, Proceed, Progress, Publish, UpdateDriver, UpdateFuture,
    },
    Core,
};

const MANIFEST: &str = "https://github.com/EveningStudy/verre/releases/latest/download/latest.json";
const STAGED: &str = ".verre-update-";
const MAX_BINARY: usize = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Manifest {
    version: String,
    pub_date: Option<String>,
    platforms: HashMap<String, Artifact>,
}

#[derive(Clone, Deserialize)]
struct Artifact {
    signature: String,
    url: String,
}

struct Release {
    version: String,
    published_at: Option<String>,
    artifact: Artifact,
}

pub struct SelfUpdater {
    source: Source,
    core: Weak<Core>,
    installing: Arc<AtomicBool>,
    restart: watch::Sender<bool>,
}

#[derive(Clone)]
struct Source {
    exe: PathBuf,
    manifest: String,
    /// The release key as Tauri writes it: a minisign public key file in base64.
    pubkey: String,
    current: String,
}

impl SelfUpdater {
    pub fn new(core: &Arc<Core>, pubkey: Option<&str>) -> std::io::Result<Arc<Self>> {
        let exe = std::env::current_exe()?;
        remove_unfinished(&exe);
        Ok(Arc::new(Self {
            source: Source {
                exe,
                manifest: MANIFEST.into(),
                pubkey: pubkey.unwrap_or_default().trim().into(),
                current: env!("CARGO_PKG_VERSION").into(),
            },
            core: Arc::downgrade(core),
            installing: Arc::default(),
            restart: watch::channel(false).0,
        }))
    }

    /// Resolves once a new binary is in place and the running one should stop.
    pub async fn restart_requested(&self) {
        let _ = self.restart.subscribe().wait_for(|restart| *restart).await;
    }

    /// Continues as the new binary in the same process, so a service manager sees no exit.
    /// Returns only when that failed.
    pub fn restart(&self, args: impl IntoIterator<Item = OsString>) -> std::io::Error {
        std::process::Command::new(&self.source.exe)
            .args(args)
            .exec()
    }
}

impl UpdateDriver for SelfUpdater {
    fn can_install(&self) -> bool {
        !self.source.pubkey.is_empty() && self.source.exe.parent().is_some_and(writable)
    }

    fn check(&self) -> UpdateFuture<'_, UpdateCheckResult> {
        Box::pin(async move {
            if !self.can_install() {
                return check_github_latest().await;
            }
            let Ok(Some(release)) = self.source.latest().await else {
                return check_github_latest().await;
            };
            let available = is_newer_version(&self.source.current, &release.version);
            Ok(UpdateCheckResult {
                current_version: self.source.current.clone(),
                available,
                can_auto_install: available,
                release_url: Some(release_page(&release.version)),
                notes: if available {
                    release_notes(&release.version).await
                } else {
                    None
                },
                latest_version: Some(release.version),
                published_at: release.published_at,
            })
        })
    }

    fn install(&self, publish: Publish, proceed: Proceed) -> UpdateFuture<'_, bool> {
        Box::pin(async move {
            let installing = Installing::begin(&self.installing)?;
            let Some(release) = self
                .source
                .latest()
                .await?
                .filter(|release| is_newer_version(&self.source.current, &release.version))
            else {
                return Ok(false);
            };
            let source = self.source.clone();
            let core = self.core.clone();
            let restart = self.restart.clone();
            tokio::spawn(async move {
                let progress = Progress::start(publish);
                match source.install(&release, &progress, proceed).await {
                    Ok(()) => {
                        if let Some(core) = core.upgrade() {
                            core.expect_restart(false);
                        }
                        progress.restarting();
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        std::mem::forget(installing);
                        restart.send_replace(true);
                    }
                    Err(error) => progress.failed(error.message),
                }
            });
            Ok(true)
        })
    }
}

impl Source {
    async fn latest(&self) -> Result<Option<Release>> {
        let mut manifest: Manifest = client()?
            .get(&self.manifest)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(unreachable)?
            .json()
            .await
            .map_err(unreachable)?;
        let platform = format!("linux-{}-cli", std::env::consts::ARCH);
        Ok(manifest
            .platforms
            .remove(&platform)
            .map(|artifact| Release {
                version: normalize_version(&manifest.version).to_owned(),
                published_at: manifest.pub_date,
                artifact,
            }))
    }

    async fn install(
        &self,
        release: &Release,
        progress: &Progress,
        proceed: Proceed,
    ) -> Result<()> {
        let bytes = download(&release.artifact.url, progress).await?;
        self.verify(&bytes, &release.artifact.signature)?;
        let source = self.clone();
        let staged = tokio::task::spawn_blocking(move || source.stage(&bytes))
            .await
            .map_err(internal)?
            .map_err(|error| internal(format!("Could not save the update: {error}")))?;
        try_out(&staged, &release.version).await?;
        if !proceed() {
            return Err(AgentError::new(
                ErrorCode::BackgroundWork,
                "Work started while the update was downloading. Install it again when it is done.",
            ));
        }
        progress.installing();
        self.replace(staged)
            .map_err(|error| internal(format!("Could not replace {}: {error}", self.exe.display())))
    }

    fn verify(&self, bytes: &[u8], signature: &str) -> Result<()> {
        let check = || -> Option<()> {
            let text = |encoded: &str| String::from_utf8(STANDARD.decode(encoded).ok()?).ok();
            let key = PublicKey::decode(&text(&self.pubkey)?).ok()?;
            let signature = Signature::decode(&text(signature.trim())?).ok()?;
            key.verify(bytes, &signature, true).ok()
        };
        check().ok_or_else(|| internal("The update's signature is not valid"))
    }

    /// Written next to the running binary, so putting it in place is a rename.
    fn stage(&self, bytes: &[u8]) -> std::io::Result<tempfile::TempPath> {
        let dir = self.exe.parent().unwrap_or(Path::new("/"));
        let mut file = tempfile::Builder::new().prefix(STAGED).tempfile_in(dir)?;
        file.write_all(bytes)?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }

    /// Keeps the version it replaces next to it as `<name>.old`.
    fn replace(&self, staged: tempfile::TempPath) -> std::io::Result<()> {
        let mut old = self.exe.clone().into_os_string();
        old.push(".old");
        let old = PathBuf::from(old);
        match std::fs::remove_file(&old) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        if std::fs::hard_link(&self.exe, &old).is_err() {
            std::fs::copy(&self.exe, &old)?;
        }
        staged.persist(&self.exe).map_err(|error| error.error)
    }
}

/// Downloads an earlier run was stopped in the middle of.
fn remove_unfinished(exe: &Path) {
    let Some(entries) = exe.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().as_bytes().starts_with(STAGED.as_bytes()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("verre/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(internal)
}

fn unreachable(error: reqwest::Error) -> AgentError {
    AgentError::new(
        ErrorCode::AgentUnavailable,
        format!("Could not get the update: {error}"),
    )
}

async fn download(url: &str, progress: &Progress) -> Result<Vec<u8>> {
    let response = client()?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(unreachable)?;
    let total = response.content_length();
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(unreachable)?;
        if bytes.len() + chunk.len() > MAX_BINARY {
            return Err(internal("The update is larger than expected"));
        }
        bytes.extend_from_slice(&chunk);
        progress.received(chunk.len(), total);
    }
    Ok(bytes)
}

/// The new binary has to start on this machine and be the announced version: the manifest is not
/// signed, so this is also what keeps an older signed release from being passed off as new.
async fn try_out(binary: &Path, version: &str) -> Result<()> {
    let run = async {
        loop {
            let output = tokio::process::Command::new(binary)
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output()
                .await;
            match output {
                // A process started while the file was being written holds it open until its own exec.
                Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                output => return output,
            }
        }
    };
    let output = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .map_err(|_| internal("The new version did not start in time"))?
        .map_err(|error| internal(format!("The new version does not start here: {error}")))?;
    let reported = String::from_utf8_lossy(&output.stdout);
    let reported = reported.split_whitespace().last().unwrap_or_default();
    if !output.status.success() || reported != version {
        return Err(internal(format!(
            "The new version did not start as {version}"
        )));
    }
    Ok(())
}

fn writable(dir: &Path) -> bool {
    CString::new(dir.as_os_str().as_bytes())
        .is_ok_and(|dir| unsafe { libc::access(dir.as_ptr(), libc::W_OK | libc::X_OK) == 0 })
}

#[cfg(test)]
mod tests {
    use axum::{routing::get, Json, Router};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    use super::*;
    use crate::{home::Home, registry::Registry};

    fn program(version: &str) -> Vec<u8> {
        format!("#!/bin/sh\necho verre-cli {version}\n").into_bytes()
    }

    /// Signs like `minisign -l`, wrapped in base64 the way the Tauri signer writes its files.
    fn sign(key: &Ed25519KeyPair, data: &[u8]) -> String {
        let signature = key.sign(data);
        let comment = "timestamp:1";
        let global = key.sign(&[signature.as_ref(), comment.as_bytes()].concat());
        let signature = [b"Ed".as_slice(), &[7; 8], signature.as_ref()].concat();
        STANDARD.encode(format!(
            "untrusted comment: signature\n{}\ntrusted comment: {comment}\n{}\n",
            STANDARD.encode(signature),
            STANDARD.encode(global)
        ))
    }

    struct Setup {
        dir: tempfile::TempDir,
        core: Arc<Core>,
        updater: SelfUpdater,
    }

    impl Setup {
        /// Version 1.0.0 is installed; the feed announces `version` and serves `binary`.
        async fn new(version: &str, binary: Vec<u8>, signed: &[u8]) -> Self {
            let key = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap();
            let public = [b"Ed".as_slice(), &[7; 8], key.public_key().as_ref()].concat();
            let pubkey = STANDARD.encode(format!(
                "untrusted comment: public key\n{}\n",
                STANDARD.encode(public)
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let platform = format!("linux-{}-cli", std::env::consts::ARCH);
            let manifest = json!({
                "version": version,
                "pub_date": "2026-01-01T00:00:00.000Z",
                "platforms": {
                    platform: {"signature": sign(&key, signed), "url": format!("http://{address}/verre")}
                }
            });
            let app = Router::new()
                .route("/latest.json", get(move || async move { Json(manifest) }))
                .route("/verre", get(move || async move { binary }));
            tokio::spawn(async move { axum::serve(listener, app).await });

            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("bin/verre");
            std::fs::create_dir(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, program("1.0.0")).unwrap();
            let home = Home::open(dir.path().join(".verre"), dir.path().into()).unwrap();
            let core = Core::new(home, Registry::default());
            let updater = SelfUpdater {
                source: Source {
                    exe,
                    manifest: format!("http://{address}/latest.json"),
                    pubkey,
                    current: "1.0.0".into(),
                },
                core: Arc::downgrade(&core),
                installing: Arc::default(),
                restart: watch::channel(false).0,
            };
            Self { dir, core, updater }
        }

        async fn install(&self, proceed: bool) -> Result<()> {
            let source = &self.updater.source;
            let release = source.latest().await?.unwrap();
            let progress = Progress::start(Arc::new(|_| {}));
            source
                .install(&release, &progress, Arc::new(move || proceed))
                .await
        }

        fn files(&self) -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(self.dir.path().join("bin"))
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (
                        entry.file_name().into_string().unwrap(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect();
            files.sort();
            files
        }

        fn assert_untouched(&self) {
            assert_eq!(self.files(), [("verre".to_owned(), program("1.0.0"))]);
        }
    }

    #[tokio::test]
    async fn installs_a_signed_release_keeps_the_old_binary_and_asks_for_a_restart() {
        let new = program("1.1.0");
        let setup = Setup::new("1.1.0", new.clone(), &new).await;
        assert!(setup.updater.can_install());
        let started = setup
            .updater
            .install(Arc::new(|_| {}), Arc::new(|| true))
            .await
            .unwrap();
        assert!(started);
        tokio::time::timeout(Duration::from_secs(20), setup.updater.restart_requested())
            .await
            .unwrap();
        assert_eq!(
            setup.files(),
            [
                ("verre".to_owned(), new),
                ("verre.old".to_owned(), program("1.0.0"))
            ]
        );
        setup.core.finish_restart();
        assert_eq!(setup.core.window_hidden_before_update(), Some(false));
        let again = setup
            .updater
            .install(Arc::new(|_| {}), Arc::new(|| true))
            .await;
        assert_eq!(again.unwrap_err().code, ErrorCode::Busy);
    }

    #[tokio::test]
    async fn waits_until_nothing_holds_the_new_binary_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verre");
        std::fs::write(&path, program("1.1.0")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let held = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let (tried, ()) = tokio::join!(try_out(&path, "1.1.0"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
        });
        tried.unwrap();
    }

    #[tokio::test]
    async fn refuses_a_binary_the_release_key_did_not_sign() {
        let setup = Setup::new("1.1.0", program("1.1.0"), b"something else").await;
        let error = setup.install(true).await.unwrap_err();
        assert!(error.message.contains("signature"), "{}", error.message);
        setup.assert_untouched();
    }

    #[tokio::test]
    async fn refuses_an_older_release_announced_as_a_newer_one() {
        let old = program("0.9.0");
        let setup = Setup::new("1.1.0", old.clone(), &old).await;
        let error = setup.install(true).await.unwrap_err();
        assert!(
            error.message.contains("did not start as 1.1.0"),
            "{}",
            error.message
        );
        setup.assert_untouched();
    }

    #[tokio::test]
    async fn leaves_the_running_version_alone_when_told_not_to_proceed() {
        let new = program("1.1.0");
        let setup = Setup::new("1.1.0", new.clone(), &new).await;
        let error = setup.install(false).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::BackgroundWork);
        setup.assert_untouched();
    }

    #[tokio::test]
    async fn does_nothing_when_already_up_to_date() {
        let same = program("1.0.0");
        let setup = Setup::new("1.0.0", same.clone(), &same).await;
        let started = setup
            .updater
            .install(Arc::new(|_| {}), Arc::new(|| true))
            .await
            .unwrap();
        assert!(!started);
        let check = setup.updater.check().await.unwrap();
        assert!(!check.available && !check.can_auto_install);
        setup.assert_untouched();
    }
}
