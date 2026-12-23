//! Account quota for ACP agents. ACP has no quota message, so a preset whose agent offers its
//! own read-only quota command declares it, and Verre runs that official command.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use verre_agent_api::{
    process::{Process, SpawnSpec},
    WireLog,
};
use verre_proto::RateLimit;

use crate::mapping::{array, timestamp};

/// A native command that prints account quota, and how to read its output.
#[derive(Clone, Copy)]
pub struct QuotaCommand {
    pub args: &'static [&'static str],
    pub parse: fn(&Value) -> Vec<RateLimit>,
    #[cfg(windows)]
    windows_env: &'static [(&'static str, &'static str)],
}

impl QuotaCommand {
    /// `agy usage --json`, available since Antigravity CLI 1.5.22. Every run would otherwise leave
    /// a log of its own in Antigravity's folder.
    pub const ANTIGRAVITY: Self = Self {
        args: &["--log-file", NULL_DEVICE, "usage", "--json"],
        parse: antigravity_usage,
        #[cfg(windows)]
        windows_env: &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
    };
}

const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Limits and the Unix milliseconds when they were read.
type Reading = (Vec<RateLimit>, i64);

/// Runs one quota command at a time and reuses a recent answer.
pub(crate) struct QuotaReader {
    command: QuotaCommand,
    last: Mutex<Option<(Instant, Option<Reading>)>>,
    running: AsyncMutex<()>,
}

impl QuotaReader {
    pub(crate) fn new(command: QuotaCommand) -> Arc<Self> {
        Arc::new(Self {
            command,
            last: Mutex::new(None),
            running: AsyncMutex::new(()),
        })
    }

    /// Returns the last observed reading while it is still fresh, without running the command.
    pub(crate) fn cached(&self, max_age: Duration) -> Option<Reading> {
        let guard = self.last.lock().unwrap();
        let (at, last) = guard.as_ref()?;
        (at.elapsed() < max_age).then(|| last.clone()).flatten()
    }

    /// The limits and when they were observed, read again when the last attempt is older than
    /// `max_age`. `None` when the command fails or reports nothing; a failure is also kept for
    /// `max_age`, so an agent without the command is not started again by every caller.
    pub(crate) async fn read(&self, spec: &SpawnSpec, max_age: Duration) -> Option<Reading> {
        let _running = self.running.lock().await;
        if let Some((at, last)) = self.last.lock().unwrap().as_ref() {
            if at.elapsed() < max_age {
                return last.clone();
            }
        }
        let mut spec = spec.clone();
        spec.args = self.command.args.iter().map(Into::into).collect();
        #[cfg(windows)]
        spec.env.extend(
            self.command
                .windows_env
                .iter()
                .map(|&(key, value)| (key.into(), value.into())),
        );
        let reading = run(spec).await.and_then(|output| {
            let limits = (self.command.parse)(&serde_json::from_str(output.trim()).ok()?);
            let observed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            (!limits.is_empty()).then_some((limits, observed))
        });
        *self.last.lock().unwrap() = Some((Instant::now(), reading.clone()));
        reading
    }
}

async fn run(spec: SpawnSpec) -> Option<String> {
    let (process, mut stdout) = Process::spawn(spec, Arc::new(WireLog::new(0))).ok()?;
    let output = tokio::time::timeout(TIMEOUT, async {
        let mut output = String::new();
        while let Some(line) = stdout.recv().await {
            output.push_str(&line.ok()?);
            output.push('\n');
            if output.len() > MAX_OUTPUT_BYTES {
                return None;
            }
        }
        process
            .wait()
            .await
            .ok()
            .filter(|status| status.success())?;
        Some(output)
    })
    .await
    .ok()
    .flatten();
    if output.is_none() {
        let _ = process.kill().await;
    }
    output
}

/// Reads `agy usage --json`: model groups, each with a 5-hour and a weekly bucket reporting the
/// remaining fraction. A reset time at the Unix epoch means the bucket has not been used.
fn antigravity_usage(value: &Value) -> Vec<RateLimit> {
    if value["status"]
        .as_str()
        .is_some_and(|status| status != "SUCCESS")
    {
        return Vec::new();
    }
    array(&value["command"]["data"]["groups"])
        .flat_map(|group| {
            let name = group["name"].as_str().unwrap_or("Antigravity");
            array(&group["buckets"]).filter_map(move |bucket| {
                let remaining = bucket["remaining_fraction"].as_f64()?;
                let window = match bucket["window"].as_str()? {
                    "weekly" => "7d",
                    "daily" => "1d",
                    other => other,
                };
                Some(RateLimit {
                    label: format!("{name} ({window})"),
                    used_percent: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                    resets_at: timestamp(&bucket["reset_time"]).filter(|at| *at > 0),
                    detail: None,
                })
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_antigravity_usage_groups_and_windows() {
        let output = json!({
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.75,
                     "reset_time": "2026-12-08T18:35:50Z"},
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.4,
                     "reset_time": "2026-12-02T22:42:10Z"}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"id": "3p-5h", "window": "5h", "remaining_fraction": 1,
                     "reset_time": "1970-01-01T00:00:00Z"},
                    {"id": "broken", "window": "5h"}
                ]}
            ]}}
        });
        let limits = antigravity_usage(&output);
        let labels: Vec<_> = limits.iter().map(|limit| limit.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Gemini Models (7d)",
                "Gemini Models (5h)",
                "Claude and GPT models (5h)"
            ]
        );
        assert!((limits[0].used_percent - 25.0).abs() < 1e-9);
        assert!((limits[1].used_percent - 60.0).abs() < 1e-9);
        assert_eq!(limits[1].resets_at, Some(1_796_251_330_000));
        assert_eq!(limits[2].used_percent, 0.0);
        assert_eq!(limits[2].resets_at, None);
        assert!(antigravity_usage(&json!({"status": "ERROR"})).is_empty());
        assert!(antigravity_usage(&json!({})).is_empty());
    }
}
