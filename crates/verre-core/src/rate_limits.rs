//! An optional rate-limit feed another local tool writes to `<VERRE_HOME>/rate-limits.json`.
//! Verre only reads that file; it never fetches quota with an agent's credentials itself.

use std::{collections::BTreeMap, fs, path::Path, sync::Arc, time::Duration};

use notify::{EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use tokio::sync::mpsc;
use verre_proto::{AgentInfo, RateLimit};

use crate::Core;

pub(crate) const FILE_NAME: &str = "rate-limits.json";
const MAX_FEED_BYTES: usize = 512 * 1024;
const MAX_LIMITS: usize = 16;
const MAX_LABEL_CHARS: usize = 64;
const MAX_TEXT_CHARS: usize = 160;
const DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(60);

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
    agents: BTreeMap<String, RawAgentLimits>,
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
    limits: Vec<RateLimit>,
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
        info.rate_limits_override = ext.override_native;
        return;
    }
    info.rate_limits = native;
    info.rate_limits_updated_at = native_at;
    info.rate_limits_source = None;
    info.rate_limits_override = false;
}

fn text(value: String, max: usize) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.chars().take(max).collect())
}

/// Reads `<root>/rate-limits.json` if present. Missing or unreadable files yield an empty map so
/// Verre stays silent when no external feed is configured.
pub(crate) fn load(root: &Path) -> BTreeMap<String, ExternalAgentRateLimits> {
    let path = root.join(FILE_NAME);
    let Ok(bytes) = fs::read(&path) else {
        return BTreeMap::new();
    };
    if bytes.len() > MAX_FEED_BYTES {
        return BTreeMap::new();
    }
    parse(&bytes)
}

pub(crate) fn parse(bytes: &[u8]) -> BTreeMap<String, ExternalAgentRateLimits> {
    let Ok(raw) = serde_json::from_slice::<RawFeed>(bytes) else {
        return BTreeMap::new();
    };
    if raw.version != 1 {
        return BTreeMap::new();
    }
    raw.agents
        .into_iter()
        .filter_map(|(id, entry)| {
            let id = id.trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let limits: Vec<RateLimit> = entry
                .limits
                .into_iter()
                .filter_map(|limit| {
                    if !limit.used_percent.is_finite() {
                        return None;
                    }
                    Some(RateLimit {
                        label: text(limit.label, MAX_LABEL_CHARS)?,
                        used_percent: limit.used_percent.clamp(0.0, 100.0),
                        resets_at: limit.resets_at,
                        detail: limit.detail.and_then(|detail| text(detail, MAX_TEXT_CHARS)),
                    })
                })
                .take(MAX_LIMITS)
                .collect();
            if limits.is_empty() {
                return None;
            }
            let source = entry.source.and_then(|source| text(source, MAX_TEXT_CHARS));
            Some((
                id,
                ExternalAgentRateLimits {
                    limits,
                    updated_at: entry.updated_at.or(raw.updated_at),
                    source,
                    override_native: entry.override_native,
                },
            ))
        })
        .collect()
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

        self.reload_external_rate_limits();
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        poll.tick().await;

        loop {
            tokio::select! {
                Some(()) = rx.recv() => {
                    tokio::time::sleep(DEBOUNCE).await;
                    while rx.try_recv().is_ok() {}
                    self.reload_external_rate_limits();
                }
                _ = poll.tick() => {
                    self.reload_external_rate_limits();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_feed_and_clamps_values() {
        let raw = br#"{
            "version": 1,
            "updatedAt": 1700000000000,
            "agents": {
                "codex": {
                    "source": "Magpie (2 accounts)",
                    "override": true,
                    "limits": [
                        {"label": "5h", "usedPercent": 8.5, "resetsAt": 1700010000000, "detail": "Plus 1: 94%"},
                        {"label": "7d", "usedPercent": 150.0, "resetsAt": null}
                    ]
                },
                "empty": { "limits": [] }
            }
        }"#;
        let parsed = parse(raw);
        assert_eq!(parsed.len(), 1);
        let codex = &parsed["codex"];
        assert!(codex.override_native);
        assert_eq!(codex.source.as_deref(), Some("Magpie (2 accounts)"));
        assert_eq!(codex.updated_at, Some(1_700_000_000_000));
        assert_eq!(codex.limits.len(), 2);
        assert_eq!(codex.limits[0].detail.as_deref(), Some("Plus 1: 94%"));
        assert_eq!(codex.limits[1].used_percent, 100.0);
    }

    #[test]
    fn ignores_unknown_version_and_malformed_json() {
        assert!(parse(br#"{"version": 2, "agents": {}}"#).is_empty());
        assert!(parse(b"not json").is_empty());
    }

    #[test]
    fn caps_feed_text_and_limit_count() {
        let limits: Vec<_> = (0..40)
            .map(|n| serde_json::json!({"label": format!("{n} {}", "x".repeat(200)), "usedPercent": 1, "resetsAt": null}))
            .collect();
        let raw =
            serde_json::json!({"agents": {"codex": {"source": "s".repeat(500), "limits": limits}}});
        let parsed = parse(raw.to_string().as_bytes());
        let codex = &parsed["codex"];
        assert_eq!(codex.limits.len(), MAX_LIMITS);
        assert_eq!(codex.limits[0].label.chars().count(), MAX_LABEL_CHARS);
        assert_eq!(
            codex.source.as_deref().map(|text| text.chars().count()),
            Some(MAX_TEXT_CHARS)
        );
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
                    info.rate_limits[0].used_percent,
                    info.rate_limits_updated_at,
                    info.rate_limits_source,
                    info.rate_limits_override,
                )
            };
        let feed_wins = |at, override_native| (9.0, at, Some("feed".into()), override_native);
        let native_wins = |at| (1.0, at, None, false);

        assert_eq!(
            shown(vec![limit(1.0)], Some(20), None),
            native_wins(Some(20))
        );
        assert_eq!(
            shown(vec![limit(1.0)], Some(20), Some(feed(Some(10), true))),
            feed_wins(Some(10), true)
        );
        assert_eq!(
            shown(vec![limit(1.0)], Some(20), Some(feed(Some(30), false))),
            feed_wins(Some(30), false)
        );
        assert_eq!(
            shown(vec![limit(1.0)], Some(20), Some(feed(Some(10), false))),
            native_wins(Some(20))
        );
        assert_eq!(
            shown(vec![limit(1.0)], Some(20), Some(feed(None, false))),
            native_wins(Some(20))
        );
        assert_eq!(
            shown(Vec::new(), None, Some(feed(None, false))),
            feed_wins(None, false)
        );
    }
}
