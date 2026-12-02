//! An optional rate-limit feed another local tool writes to `<VERRE_HOME>/rate-limits.json`.
//! Verre only reads that file; it never fetches quota with an agent's credentials itself.

use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read},
    path::Path,
    sync::Arc,
    time::Duration,
};

use notify::{EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use verre_proto::{AgentInfo, RateLimit};

use crate::Core;

pub(crate) const FILE_NAME: &str = "rate-limits.json";
const MAX_FEED_BYTES: u64 = 512 * 1024;
const MAX_LIMITS: usize = 16;
const MAX_LABEL_CHARS: usize = 64;
const MAX_TEXT_CHARS: usize = 160;
/// Timestamps are Unix milliseconds; anything before 2001 is most likely seconds.
const MIN_MILLIS: i64 = 1_000_000_000_000;
const MAX_MILLIS: i64 = 4_102_444_800_000;
/// A feed stamped further ahead than this has no usable time, so it cannot outrank native readings.
const FUTURE_SLACK_MS: i64 = 5 * 60 * 1000;
const DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) type Feed = BTreeMap<String, ExternalAgentRateLimits>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExternalAgentRateLimits {
    pub limits: Vec<RateLimit>,
    pub updated_at: Option<i64>,
    pub source: Option<String>,
    pub override_native: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFeed {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    updated_at: Option<i64>,
    #[serde(default)]
    agents: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAgentLimits {
    #[serde(default)]
    updated_at: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default, rename = "override")]
    override_native: bool,
    #[serde(default)]
    limits: Vec<Value>,
}

fn default_version() -> u32 {
    1
}

/// The one rule for which limits an agent shows. A feed entry marked `override` always wins.
/// Otherwise the newer of the native reading and the feed entry wins, and either one fills in
/// when the other is missing.
pub(crate) fn resolve(
    info: &mut AgentInfo,
    native: Vec<RateLimit>,
    native_at: Option<i64>,
    external: Option<&ExternalAgentRateLimits>,
) {
    if let Some(ext) = external
        .filter(|ext| ext.override_native || native.is_empty() || ext.updated_at >= native_at)
    {
        info.rate_limits = ext.limits.clone();
        info.rate_limits_updated_at = ext.updated_at;
        info.rate_limits_source = ext.source.clone();
        info.rate_limits_external = true;
        return;
    }
    info.rate_limits = native;
    info.rate_limits_updated_at = native_at;
    info.rate_limits_source = None;
    info.rate_limits_external = false;
}

fn text(value: String, max: usize) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.chars().take(max).collect())
}

fn millis(value: Option<i64>) -> Option<i64> {
    value.filter(|at| (MIN_MILLIS..=MAX_MILLIS).contains(at))
}

/// Reads `<root>/rate-limits.json`. A missing file is an empty feed. `None` means the file could
/// not be used right now (being replaced, too large, not a plain file, not JSON), so the caller
/// keeps what it had.
pub(crate) fn load(root: &Path) -> Option<Feed> {
    let path = root.join(FILE_NAME);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_FEED_BYTES => {}
        Ok(_) => return None,
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(Feed::new()),
        Err(_) => return None,
    }
    let file = open_plain(&path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FEED_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FEED_BYTES {
        return None;
    }
    parse(&bytes, crate::now())
}

/// Opens without following a link, and without blocking on a FIFO.
fn open_plain(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// One malformed agent entry or limit is dropped without discarding the rest of the feed.
pub(crate) fn parse(bytes: &[u8], now: i64) -> Option<Feed> {
    let raw = serde_json::from_slice::<RawFeed>(bytes).ok()?;
    if raw.version != 1 {
        return Some(Feed::new());
    }
    let feed_updated_at = millis(raw.updated_at);
    Some(
        raw.agents
            .into_iter()
            .filter_map(|(id, entry)| {
                let id = id.trim().to_owned();
                let entry = serde_json::from_value::<RawAgentLimits>(entry).ok()?;
                if id.is_empty() {
                    return None;
                }
                let limits: Vec<RateLimit> = entry
                    .limits
                    .into_iter()
                    .filter_map(|limit| {
                        let limit = serde_json::from_value::<RateLimit>(limit).ok()?;
                        if !limit.used_percent.is_finite() {
                            return None;
                        }
                        Some(RateLimit {
                            label: text(limit.label, MAX_LABEL_CHARS)?,
                            used_percent: limit.used_percent.clamp(0.0, 100.0),
                            resets_at: millis(limit.resets_at),
                            detail: limit.detail.and_then(|detail| text(detail, MAX_TEXT_CHARS)),
                        })
                    })
                    .take(MAX_LIMITS)
                    .collect();
                if limits.is_empty() {
                    return None;
                }
                Some((
                    id,
                    ExternalAgentRateLimits {
                        limits,
                        updated_at: millis(entry.updated_at)
                            .or(feed_updated_at)
                            .filter(|at| *at <= now + FUTURE_SLACK_MS),
                        source: entry.source.and_then(|source| text(source, MAX_TEXT_CHARS)),
                        override_native: entry.override_native,
                    },
                ))
            })
            .collect(),
    )
}

fn touches_feed(event: &notify::Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(FILE_NAME))
        })
}

impl Core {
    pub(crate) async fn rate_limits_worker(self: Arc<Self>) {
        let (tx, mut rx) = mpsc::channel::<()>(8);
        let _watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if event.as_ref().map_or(true, touches_feed) {
                let _ = tx.try_send(());
            }
        })
        .ok()
        .and_then(|mut watcher| {
            watcher
                .watch(self.home.root(), RecursiveMode::NonRecursive)
                .ok()
                .map(|()| watcher)
        });

        let core = &*self;
        let reload = || {
            let root = core.home.root().to_path_buf();
            async move {
                if let Ok(Some(feed)) = tokio::task::spawn_blocking(move || load(&root)).await {
                    core.reload_external_rate_limits(feed);
                }
            }
        };
        reload().await;
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        poll.tick().await;

        loop {
            tokio::select! {
                Some(()) = rx.recv() => {
                    tokio::time::sleep(DEBOUNCE).await;
                    while rx.try_recv().is_ok() {}
                    reload().await;
                }
                _ = poll.tick() => reload().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn parses_valid_feed_and_isolates_bad_entries() {
        let raw = br#"{
            "version": 1,
            "updatedAt": 1700000000000,
            "agents": {
                "codex": {
                    "source": "Magpie (2 accounts)",
                    "override": true,
                    "limits": [
                        {"label": "5h", "usedPercent": 8.5, "resetsAt": 1700010000000, "detail": "Plus 1: 94%"},
                        {"label": "7d", "usedPercent": 150.0, "resetsAt": 1700010000},
                        {"label": "bad", "usedPercent": "x"}
                    ]
                },
                "claude": {"updatedAt": 1700000000, "limits": [{"label": "5h", "usedPercent": 1, "resetsAt": null}]},
                "kiro": {"updatedAt": 4000000000000, "limits": [{"label": "Monthly", "usedPercent": 1, "resetsAt": null}]},
                "broken": {"limits": "nope"},
                "empty": {"limits": []}
            }
        }"#;
        let parsed = parse(raw, NOW).unwrap();
        assert_eq!(
            parsed.keys().collect::<Vec<_>>(),
            ["claude", "codex", "kiro"]
        );
        let codex = &parsed["codex"];
        assert!(codex.override_native);
        assert_eq!(codex.source.as_deref(), Some("Magpie (2 accounts)"));
        assert_eq!(codex.updated_at, Some(1_700_000_000_000));
        assert_eq!(codex.limits.len(), 2);
        assert_eq!(codex.limits[0].detail.as_deref(), Some("Plus 1: 94%"));
        assert_eq!(codex.limits[1].used_percent, 100.0);
        assert_eq!(
            codex.limits[1].resets_at, None,
            "seconds are not milliseconds"
        );
        assert_eq!(parsed["claude"].updated_at, Some(1_700_000_000_000));
        assert_eq!(
            parsed["kiro"].updated_at, None,
            "a future stamp cannot outrank native"
        );
    }

    #[test]
    fn unknown_version_is_empty_and_malformed_json_is_unusable() {
        assert_eq!(
            parse(br#"{"version": 2, "agents": {}}"#, NOW),
            Some(Feed::new())
        );
        assert_eq!(parse(b"not json", NOW), None);
        assert_eq!(
            parse(br#"{"version": 1, "agents": {"codex": {"li"#, NOW),
            None
        );
    }

    #[test]
    fn caps_feed_text_and_limit_count() {
        let limits: Vec<_> = (0..40)
            .map(|n| serde_json::json!({"label": format!("{n} {}", "x".repeat(200)), "usedPercent": 1, "resetsAt": null}))
            .collect();
        let raw =
            serde_json::json!({"agents": {"codex": {"source": "s".repeat(500), "limits": limits}}});
        let parsed = parse(raw.to_string().as_bytes(), NOW).unwrap();
        let codex = &parsed["codex"];
        assert_eq!(codex.limits.len(), MAX_LIMITS);
        assert_eq!(codex.limits[0].label.chars().count(), MAX_LABEL_CHARS);
        assert_eq!(
            codex.source.as_deref().map(|text| text.chars().count()),
            Some(MAX_TEXT_CHARS)
        );
    }

    #[test]
    fn load_reads_only_a_small_plain_file() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(load(root.path()), Some(Feed::new()));
        let path = root.path().join(FILE_NAME);
        fs::write(
            &path,
            br#"{"agents": {"codex": {"limits": [{"label": "5h", "usedPercent": 1, "resetsAt": null}]}}}"#,
        )
        .unwrap();
        assert_eq!(load(root.path()).map(|feed| feed.len()), Some(1));
        fs::write(&path, vec![b' '; MAX_FEED_BYTES as usize + 1]).unwrap();
        assert_eq!(load(root.path()), None);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(load(root.path()), None);
    }

    #[test]
    fn resolve_covers_override_recency_and_fallback() {
        let limit = |percent: f64| RateLimit {
            label: "5h".into(),
            used_percent: percent,
            resets_at: None,
            detail: None,
        };
        let feed = |at: Option<i64>, override_native: bool| ExternalAgentRateLimits {
            limits: vec![limit(9.0)],
            updated_at: at,
            source: Some("feed".into()),
            override_native,
        };
        let shown =
            |native: Vec<RateLimit>, at: Option<i64>, ext: Option<ExternalAgentRateLimits>| {
                let mut info = crate::registry::disabled_info("codex");
                resolve(&mut info, native, at, ext.as_ref());
                (
                    info.rate_limits.first().map(|limit| limit.used_percent),
                    info.rate_limits_updated_at,
                    info.rate_limits_source,
                    info.rate_limits_external,
                )
            };
        let feed_wins = |at| (Some(9.0), at, Some("feed".into()), true);
        let native_wins = |at| (Some(1.0), at, None, false);
        let native = || vec![limit(1.0)];

        assert_eq!(shown(native(), Some(20), None), native_wins(Some(20)));
        assert_eq!(
            shown(native(), Some(20), Some(feed(Some(10), true))),
            feed_wins(Some(10))
        );
        assert_eq!(
            shown(native(), Some(20), Some(feed(Some(30), false))),
            feed_wins(Some(30))
        );
        assert_eq!(
            shown(native(), Some(20), Some(feed(Some(20), false))),
            feed_wins(Some(20))
        );
        assert_eq!(
            shown(native(), Some(20), Some(feed(Some(10), false))),
            native_wins(Some(20))
        );
        assert_eq!(
            shown(native(), Some(20), Some(feed(None, false))),
            native_wins(Some(20))
        );
        assert_eq!(
            shown(Vec::new(), None, Some(feed(None, false))),
            feed_wins(None)
        );
        assert_eq!(shown(Vec::new(), None, None), (None, None, None, false));
    }
}
