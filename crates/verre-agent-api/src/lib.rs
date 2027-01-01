use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::{mpsc, watch};
use verre_proto::{
    rpc::{AuthenticateResult, ErrorCode, RewindFilesResult, RpcError},
    AgentInfo, ConfigCategory, ConfigOption, ContentBlock, HistoryEditCapabilities, ItemKind,
    MentionTarget, QueuedMessage, RequestResolution, SideAnswer, SlashCommand, ThreadSource,
    ThreadStatus, ThreadUsage, ToolStatus,
};

pub use async_trait::async_trait;
pub use wirelog::WireLog;

pub mod detection;
pub mod drift;
pub mod jsonrpc;
pub mod process;
pub mod wirelog;

/// Local display fallback only. Never used in place of a user or agent supplied name.
pub fn prompt_title(text: &str) -> String {
    let line = plain_title(title_line(text));
    let mut title = String::new();
    let mut chars = 0usize;
    for word in line.split_whitespace() {
        if !title.is_empty() {
            if title.ends_with(['.', '?', '!']) && chars >= 16 {
                break;
            }
            title.push(' ');
            chars += 1;
        }
        for c in word.chars() {
            if chars >= 64 {
                return format!("{}…", title.trim_end());
            }
            title.push(c);
            chars += 1;
            if matches!(c, '。' | '！' | '？') && chars >= 8 {
                return title;
            }
        }
    }
    if title.is_empty() {
        text.trim().chars().take(64).collect()
    } else {
        title
    }
}

/// The first line of a message as a title of at most `max_chars`, without its Markdown marks.
pub fn derived_title(text: &str, max_chars: usize) -> String {
    let title: String = plain_title(title_line(text))
        .chars()
        .take(max_chars)
        .collect();
    if title.is_empty() {
        text.trim().chars().take(max_chars).collect()
    } else {
        title
    }
}

/// The first line that says something: not quoted and not inside a code block.
fn title_line(text: &str) -> &str {
    let mut in_fence = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() || trimmed.starts_with('>') {
            continue;
        }
        return trimmed;
    }
    // All quote or code: its first line of text.
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))
        .unwrap_or_default()
}

/// `line` without the Markdown marks a title would show as symbols: heading, quote, list and task
/// marks, link and image syntax, bold, italic, strike-through and code marks.
fn plain_title(line: &str) -> String {
    let mut line = line.trim();
    while let Some(rest) = strip_block_mark(line) {
        line = rest.trim_start();
    }
    let mut code = Vec::new();
    let mut text = String::new();
    let mut parts = line.split('`').peekable();
    let mut inside = false;
    while let Some(part) = parts.next() {
        if inside && parts.peek().is_some() {
            text.push('\u{1}');
            code.push(part);
        } else {
            if inside {
                text.push('`');
            }
            text.push_str(part);
        }
        inside = !inside;
    }
    let text = strip_links(&text);
    let text = strip_pairs(&text, "**");
    let text = strip_pairs(&text, "~~");
    let text = strip_emphasis(&text);
    let mut code = code.into_iter();
    let mut plain = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{1}' => plain.push_str(code.next().unwrap_or_default()),
            c => plain.push(c),
        }
    }
    plain
}

fn strip_block_mark(line: &str) -> Option<&str> {
    let marked = |rest: &'_ str| rest.starts_with(char::is_whitespace);
    let hashes = line.len() - line.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) && marked(&line[hashes..]) {
        return Some(&line[hashes..]);
    }
    if let Some(rest) = line.strip_prefix('>') {
        return Some(rest);
    }
    if let Some(rest) = line
        .strip_prefix(['-', '*', '+'])
        .filter(|rest| marked(rest))
    {
        return Some(rest);
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if (1..=9).contains(&digits) {
        if let Some(rest) = line[digits..]
            .strip_prefix(['.', ')'])
            .filter(|rest| marked(rest))
        {
            return Some(rest);
        }
    }
    ["[ ]", "[x]", "[X]"]
        .iter()
        .find_map(|task| line.strip_prefix(task).filter(|rest| marked(rest)))
}

/// `[text](url)` and `![alt](url)` as their text.
fn strip_links(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(close) = rest.find("](") {
        let link = opening_bracket(&rest[..close]).zip(rest[close + 2..].find(')'));
        let Some((open, end)) = link else {
            plain.push_str(&rest[..close + 2]);
            rest = &rest[close + 2..];
            continue;
        };
        let before = &rest[..open];
        plain.push_str(before.strip_suffix('!').unwrap_or(before));
        plain.push_str(&rest[open + 1..close]);
        rest = &rest[close + 3 + end..];
    }
    plain.push_str(rest);
    plain
}

/// The `[` pairing with a `]` that would follow `head`, unless it indexes a word, as in
/// `handlers[name](event)`.
fn opening_bracket(head: &str) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in head.char_indices().rev() {
        match c {
            ']' => depth += 1,
            '[' if depth > 0 => depth -= 1,
            '[' => {
                let indexes = head[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                return (!indexes).then_some(at);
            }
            _ => {}
        }
    }
    None
}

fn strip_pairs(text: &str, mark: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(mark) {
        let body = &rest[open + mark.len()..];
        let Some(close) = body.find(mark).filter(|&at| {
            at > 0
                && !body.starts_with(char::is_whitespace)
                && !body[..at].ends_with(char::is_whitespace)
        }) else {
            break;
        };
        plain.push_str(&rest[..open]);
        plain.push_str(&body[..close]);
        rest = &body[close + mark.len()..];
    }
    plain.push_str(rest);
    plain
}

/// Single `*word*` emphasis, leaving globs such as `*.rs` and products such as `a * b`.
fn strip_emphasis(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let word = |at: Option<&char>| at.is_some_and(char::is_ascii_alphanumeric);
    let space = |at: Option<&char>| at.is_none_or(|c| c.is_whitespace());
    let mut drop = vec![false; chars.len()];
    let mut at = 0;
    while at < chars.len() {
        let opens = chars[at] == '*'
            && !word(at.checked_sub(1).and_then(|before| chars.get(before)))
            && !space(chars.get(at + 1))
            && chars.get(at + 1) != Some(&'*');
        let close = opens
            .then(|| {
                (at + 2..chars.len()).find(|&end| {
                    chars[end] == '*' && !space(chars.get(end - 1)) && !word(chars.get(end + 1))
                })
            })
            .flatten();
        match close {
            Some(end) => {
                drop[at] = true;
                drop[end] = true;
                at = end + 1;
            }
            None => at += 1,
        }
    }
    chars
        .into_iter()
        .zip(drop)
        .filter_map(|(c, drop)| (!drop).then_some(c))
        .collect()
}

#[test]
fn local_title_skips_quotes_and_long_details() {
    assert_eq!(
        prompt_title("> quoted\n\n## Check the export dialog. More details"),
        "Check the export dialog."
    );
    assert_eq!(
        prompt_title("```ts\nconst x = 1;\n```\n\nFix the export button."),
        "Fix the export button."
    );
    assert!(prompt_title(&"a".repeat(150)).ends_with('…'));
}

#[test]
fn titles_drop_markdown_marks() {
    for (message, title) in [
        (
            "- [ ] **Fix** the `login_flow` bug",
            "Fix the login_flow bug",
        ),
        ("1. ~~old~~ *new* plan", "old new plan"),
        (
            "See [the docs](https://x.test/a) and ![shot](a.png)",
            "See the docs and shot",
        ),
        ("### 修复**导出**按钮", "修复导出按钮"),
        (
            "[Bug] crash, see [log](x) and [see [1]](y)",
            "[Bug] crash, see log and see [1]",
        ),
        (
            "Fix handlers[name](event) in [1] ](2)",
            "Fix handlers[name](event) in [1] ](2)",
        ),
        ("请看[文档](https://x.test)和 [a](b", "请看文档和 [a](b"),
        (
            "Lint *.rs and *.ts files, 2 * 3",
            "Lint *.rs and *.ts files, 2 * 3",
        ),
        (
            "Why does `a ** b` fail for #123?",
            "Why does a ** b fail for #123?",
        ),
        ("#123 is broken", "#123 is broken"),
        ("unclosed `tick and **bold", "unclosed `tick and **bold"),
    ] {
        assert_eq!(derived_title(message, 100), title, "{message}");
    }
    assert_eq!(derived_title("```\ncode\n```", 100), "code");
}

pub type Result<T> = std::result::Result<T, AgentError>;
pub type EventSink = mpsc::UnboundedSender<SessionEvent>;

pub fn normalize_option_danger(options: &mut [ConfigOption]) {
    for option in options {
        let id = option.id.to_lowercase();
        let name = option.name.to_lowercase();
        let matches_option = |term| id.contains(term) || name.contains(term);
        let mode = id
            .split("model")
            .chain(name.split("model"))
            .any(|part| part.contains("mode"));
        // A switch named after what it lifts, such as "Auto-approve all tools".
        let lifts = [
            "auto-approve",
            "auto_approve",
            "auto approve",
            "autoapprove",
            "allow-all",
            "allow_all",
            "allow all",
            "skip-perm",
            "skip_perm",
            "skip perm",
            "bypass",
            "yolo",
        ]
        .into_iter()
        .any(matches_option);
        if option.category != ConfigCategory::Mode
            && !mode
            && !lifts
            && ![
                "perm",
                "approval",
                "sandbox",
                "autopilot",
                "trust",
                "safety",
                "policy",
            ]
            .into_iter()
            .any(matches_option)
        {
            continue;
        }
        let autopilot = lifts || matches_option("autopilot");
        let approval = matches_option("approval");
        for choice in &mut option.choices {
            choice.danger |= (approval && choice.value.trim().eq_ignore_ascii_case("never"))
                || [&choice.value, &choice.name].into_iter().any(|text| {
                    let text = text.trim().to_lowercase();
                    (autopilot && matches!(text.as_str(), "on" | "true" | "enabled" | "always"))
                        || [
                            "bypass",
                            "yolo",
                            "danger",
                            "full-access",
                            "full_access",
                            "full access",
                            "unrestricted",
                            "skip-permissions",
                            "skip_permissions",
                            "dontask",
                            "dont-ask",
                            "autonomous",
                            "trust-all",
                            "trust_all",
                            "allow-all",
                            "allow_all",
                            "turbo",
                        ]
                        .into_iter()
                        .any(|term| text.contains(term))
                });
        }
    }
}

#[cfg(test)]
#[test]
fn normalizes_builtin_and_custom_agent_choices() {
    use serde_json::json;

    for (id, category, value, label, danger) in [
        (
            "mode",
            "mode",
            "bypassPermissions",
            "Bypass permissions",
            true,
        ),
        (
            "permissions",
            "other",
            ":danger-full-access",
            "Full access",
            true,
        ),
        ("approvalPolicy", "other", "never", "Never", true),
        ("mode", "mode", "bypass", "Bypass", true),
        ("mode", "mode", "autonomous", "Autonomous", true),
        ("autopilot", "other", "on", "On", true),
        ("autopilot", "other", "choice-id", "Enabled", true),
        ("mode", "mode", "auto", "Auto", false),
        ("toolSafety", "other", "YOLO", "Advanced", true),
        ("mode", "mode", "turbo", "Turbo", true),
        ("model", "model", "yolo", "YOLO", false),
        ("auto_approve", "other", "true", "true", true),
        ("auto_approve", "other", "false", "false", false),
        ("model", "model", "gpt-4-turbo", "GPT-4 Turbo", false),
    ] {
        let mut option: ConfigOption = serde_json::from_value(json!({
            "id": id, "name": id, "category": category, "currentValue": value,
            "choices": [{"value": value, "name": label}]
        }))
        .unwrap();
        normalize_option_danger(std::slice::from_mut(&mut option));
        assert_eq!(option.choices[0].danger, danger, "{id}={value}");
    }
    let mut option: ConfigOption = serde_json::from_value(json!({
        "id": "mode", "name": "Mode", "category": "mode", "currentValue": "auto",
        "choices": [
            {"value": "vendor-unsafe", "name": "Advanced", "danger": true},
            {"value": "default", "name": "Default"},
            {"value": "vibe", "name": "Vibe"},
            {"value": "plan", "name": "Plan"},
            {"value": "spec", "name": "Spec"},
            {"value": "ask", "name": "Ask"},
            {"value": "smart", "name": "Smart"},
            {"value": "accept-edits", "name": "Accept edits"},
            {"value": "acceptEdits", "name": "Accept edits"},
            {"value": "read-only", "name": "Read only"},
            {"value": "workspace-write", "name": "Workspace write"},
            {"value": "off", "name": "Off"},
            {"value": "false", "name": "False"}
        ]
    }))
    .unwrap();
    normalize_option_danger(std::slice::from_mut(&mut option));
    assert!(option.choices[0].danger);
    assert!(option.choices[1..].iter().all(|choice| !choice.danger));
}

pub fn gateway_origin(value: &str, official_hosts: &[&str]) -> Option<String> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || official_hosts.contains(&url.host_str()?.trim_end_matches('.'))
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn codex_subagent(source: &str) -> bool {
    let source = source.to_ascii_lowercase();
    source.contains("subagent") || source.contains("sub_agent")
}

pub fn codex_web_source(source: &serde_json::Value) -> bool {
    matches!(
        source.as_str().or_else(|| source["custom"].as_str()),
        Some("chatgpt" | "cloud")
    )
}

pub fn codex_internal_source(source: &serde_json::Value) -> bool {
    source.as_str().map_or_else(
        || {
            source.as_object().is_some_and(|fields| {
                fields.iter().any(|(key, value)| {
                    codex_subagent(key) || value.as_str().is_some_and(codex_subagent)
                })
            })
        },
        codex_subagent,
    )
}

pub fn session_is_internal(
    agent_id: &str,
    source: ThreadSource,
    origin: Option<&str>,
    title: &str,
    preview: Option<&str>,
) -> bool {
    if source == ThreadSource::Verre {
        return false;
    }
    source == ThreadSource::Exec
        || (agent_id == "codex"
            && (origin.is_some_and(codex_subagent)
                || (origin == Some("history projection")
                    && title == "Codex thread"
                    && preview.unwrap_or_default().trim().is_empty())))
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
}

impl AgentError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Lets the user take a message back while its agent is still starting. A message is either taken
/// back or handed to the agent, never both.
#[derive(Debug, Clone)]
pub struct SendGate(Arc<watch::Sender<SendState>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendState {
    Waiting,
    Sent,
    Cancelled,
}

impl Default for SendGate {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(SendState::Waiting)))
    }
}

impl SendGate {
    fn settle(&self, to: SendState) -> SendState {
        let mut settled = to;
        self.0.send_if_modified(|state| {
            let waiting = *state == SendState::Waiting;
            if waiting {
                *state = to;
            }
            settled = *state;
            waiting
        });
        settled
    }

    /// Call right before the message goes to the agent. Fails when the user took it back.
    pub fn commit(&self) -> Result<()> {
        match self.settle(SendState::Sent) {
            SendState::Cancelled => Err(cancelled()),
            _ => Ok(()),
        }
    }

    /// Whether the message was taken back before it went to the agent.
    pub fn cancel(&self) -> bool {
        self.settle(SendState::Cancelled) == SendState::Cancelled
    }

    /// Runs `work`, dropping it as soon as the user takes the message back.
    pub async fn unless_cancelled<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let mut state = self.0.subscribe();
        tokio::select! {
            biased;
            _ = state.wait_for(|state| *state == SendState::Cancelled) => Err(cancelled()),
            result = work => result,
        }
    }
}

fn cancelled() -> AgentError {
    AgentError::new(ErrorCode::Cancelled, "The message was not sent")
}

#[tokio::test]
async fn a_message_is_either_sent_or_taken_back() {
    let sent = SendGate::default();
    sent.commit().unwrap();
    assert!(!sent.cancel());
    sent.commit().unwrap();
    assert_eq!(sent.unless_cancelled(async { Ok(1) }).await.unwrap(), 1);

    let taken = SendGate::default();
    let waiting = taken.clone();
    let start = tokio::spawn(async move {
        waiting
            .unless_cancelled(std::future::pending::<Result<()>>())
            .await
    });
    tokio::task::yield_now().await;
    assert!(taken.cancel());
    assert!(taken.cancel());
    assert_eq!(taken.commit().unwrap_err().code, ErrorCode::Cancelled);
    assert_eq!(start.await.unwrap().unwrap_err().code, ErrorCode::Cancelled);
}

impl From<AgentError> for RpcError {
    fn from(error: AgentError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Upsert by id. The core assigns ordinals.
    Item(ItemDraft),
    /// The native runtime confirmed the end item for a live turn.
    TurnConfirmed {
        end_item_id: String,
    },
    UserMessageAlias {
        item_id: String,
        native_id: String,
    },
    TextDelta {
        item_id: String,
        delta: String,
    },
    Status(ThreadStatus),
    ToolOutcome {
        call_id: String,
        status: ToolStatus,
        exit_code: Option<i32>,
    },
    Title(String),
    Model(Option<String>),
    Options(Vec<ConfigOption>),
    Commands(Vec<SlashCommand>),
    Usage(ThreadUsage),
    /// Every message the agent has taken into the running turn but not read yet, oldest first.
    Steering(Vec<QueuedMessage>),
    AuthRequired,
    Closed {
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemDraft {
    pub id: String,
    pub ts: Option<i64>,
    pub turn_id: Option<String>,
    pub kind: ItemKind,
}

impl ItemDraft {
    pub fn turn_end(
        turn_id: &str,
        stop_reason: verre_proto::StopReason,
        ts: Option<i64>,
        duration_ms: Option<u64>,
        usage: Option<verre_proto::TokenUsage>,
    ) -> Self {
        Self {
            id: format!("{turn_id}:end"),
            ts,
            turn_id: Some(turn_id.to_owned()),
            kind: ItemKind::TurnEnd {
                stop_reason,
                duration_ms,
                usage,
                run: verre_proto::TurnRun::default(),
            },
        }
    }

    #[must_use]
    pub fn with_run(mut self, turn_run: verre_proto::TurnRun) -> Self {
        if let ItemKind::TurnEnd { run, .. } = &mut self.kind {
            *run = turn_run;
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct AgentOptions {
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
}

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub native_id: String,
    /// Empty when the agent gave no title; the core then keeps the one it already knows.
    pub title: String,
    pub preview: Option<String>,
    pub cwd: Option<PathBuf>,
    pub created_at: Option<i64>,
    pub updated_at: i64,
    pub source: ThreadSource,
    pub origin: Option<String>,
    pub model: Option<String>,
    pub resumable: bool,
    pub parent_native_id: Option<String>,
    pub internal: bool,
}

impl SessionRecord {
    pub fn classify(mut self, agent_id: &str) -> Self {
        self.internal |= session_is_internal(
            agent_id,
            self.source,
            self.origin.as_deref(),
            &self.title,
            self.preview.as_deref(),
        );
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionPage {
    pub sessions: Vec<SessionRecord>,
    pub next_cursor: Option<String>,
    pub incomplete: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// Oldest first. IDs should match live item IDs when the native protocol allows it.
    pub items: Vec<ItemDraft>,
    pub usage: ThreadUsage,
    /// The items come from a store that names them differently from the live session, so they
    /// replace a session's items instead of merging with them.
    pub store_ids: bool,
}

#[derive(Debug, Clone)]
pub struct StartRequest {
    pub cwd: PathBuf,
    pub content: Vec<ContentBlock>,
    /// Only choices the user changed from the agent's defaults.
    pub options: BTreeMap<String, String>,
    pub gate: SendGate,
}

#[derive(Debug, Clone)]
pub struct SessionWatch {
    pub paths: Vec<PathBuf>,
    pub relevant: fn(&str) -> bool,
}

#[async_trait]
pub trait Agent: Send + Sync + 'static {
    fn id(&self) -> &str;
    /// Fast non-spawning binary check used to seed UI state before `info()` probes finish.
    fn snapshot(&self) -> Option<AgentInfo> {
        None
    }
    /// Fast version lookup used to key cached options without waiting for full startup probes.
    async fn version(&self) -> Option<String> {
        self.snapshot().and_then(|info| info.version)
    }
    /// Reads account rate limits in the background without blocking `info()`.
    async fn rate_limits(&self) -> Option<(Vec<verre_proto::RateLimit>, i64)> {
        None
    }
    async fn info(&self) -> AgentInfo;
    async fn authenticate(&self, method_id: &str) -> Result<AuthenticateResult>;
    fn process_auth(&self) -> Option<verre_proto::AuthState> {
        None
    }
    /// Whether a sign-in the user started is still waiting inside the agent's process, so stopping
    /// the process would lose it.
    fn signing_in(&self) -> bool {
        false
    }
    async fn recover_auth(&self) -> Result<bool> {
        Ok(false)
    }
    async fn maintain(&self) {}
    /// Whether the agent's own process is running, so a protocol call needs no launch.
    fn runtime_running(&self) -> bool {
        false
    }
    /// Folders where the agent records its sessions, and which file names there mean a session
    /// changed. Watching them tells Verre when listing is worth a protocol call.
    fn session_watch(&self) -> Option<SessionWatch> {
        None
    }
    /// Commands implemented by the adapter regardless of folder or cached agent version.
    fn native_commands(&self) -> Option<Vec<SlashCommand>> {
        None
    }

    fn options_need_session(&self) -> bool {
        false
    }
    /// Reading options without a session starts no new agent process and runs none of the user's
    /// hooks, so an idle thread may read them only to show its pickers.
    fn options_are_passive(&self) -> bool {
        false
    }
    async fn options_without_session(&self, _cwd: Option<&Path>) -> Result<AgentOptions> {
        Ok(AgentOptions::default())
    }
    async fn options(
        &self,
        cwd: Option<&Path>,
        selected: &BTreeMap<String, String>,
    ) -> Result<AgentOptions>;
    async fn prepare_options(
        &self,
        cwd: Option<&Path>,
        selected: &BTreeMap<String, String>,
    ) -> Result<AgentOptions> {
        self.options(cwd, selected).await
    }
    /// Entries of the agent's own catalogue that the composer's `@` menu offers for `cwd`.
    async fn mentions(&self, _cwd: &Path) -> Result<Vec<MentionTarget>> {
        Ok(Vec::new())
    }
    async fn list(&self, cursor: Option<String>) -> Result<SessionPage>;
    async fn list_without_runtime(&self) -> Result<Option<SessionPage>> {
        Ok(None)
    }
    /// Whether a background indexer may use read() without changing the session lifecycle.
    fn background_replay(&self) -> bool {
        true
    }
    /// Read stored items without creating a live Verre session.
    async fn read(&self, native_id: &str, cwd: Option<&Path>) -> Result<Transcript>;
    async fn read_without_runtime(&self, _native_id: &str) -> Result<Option<Transcript>> {
        Ok(None)
    }
    /// Create a native session and submit the first prompt.
    async fn start(&self, req: StartRequest, sink: EventSink) -> Result<Arc<dyn Session>>;
    async fn attach(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        sink: EventSink,
    ) -> Result<Arc<dyn Session>>;
    fn resume_option_at_launch(&self, _id: &str) -> bool {
        false
    }
    fn resume_option_requires_detach(&self, _id: &str) -> bool {
        false
    }
    fn retry_option_on_resume(&self, _id: &str, _error: &AgentError) -> bool {
        false
    }
    async fn attach_with_options(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        _options: BTreeMap<String, String>,
        sink: EventSink,
    ) -> Result<Arc<dyn Session>> {
        self.attach(native_id, cwd, sink).await
    }
    async fn fork(
        &self,
        _native_id: &str,
        _cwd: Option<&Path>,
        _turn_id: Option<&str>,
        _sink: EventSink,
    ) -> Result<Arc<dyn Session>> {
        Err(AgentError::new(
            ErrorCode::NotResumable,
            "This agent does not support native session forking",
        ))
    }
    fn history_edit_capabilities(&self) -> HistoryEditCapabilities {
        HistoryEditCapabilities::default()
    }
    /// Removes the prompt that began `before_turn_id`, and everything after it, from the stored
    /// conversation. Returns only once the agent has saved the change.
    async fn rollback_conversation(
        &self,
        _native_id: &str,
        _cwd: Option<&Path>,
        _before_turn_id: &str,
        _last_seen_user_message_id: &str,
    ) -> Result<()> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "Agent does not support conversation rollback",
        ))
    }
    /// Renames a stored session in the agent's own records, the way the agent's own rename does.
    /// Unless `manages_attached_sessions`, the session is not attached in Verre.
    async fn rename(&self, _native_id: &str, _cwd: Option<&Path>, _title: &str) -> Result<()> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "This agent has no rename of its own",
        ))
    }
    /// Archives or restores a stored session in the agent's own records. Unless
    /// `manages_attached_sessions`, the session is not attached in Verre.
    async fn set_archived(
        &self,
        _native_id: &str,
        _cwd: Option<&Path>,
        _archived: bool,
    ) -> Result<()> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "This agent has no archive of its own",
        ))
    }
    /// Whether `rename` and `set_archived` also work while the session is attached in Verre, so
    /// the core need not release it first.
    fn manages_attached_sessions(&self) -> bool {
        false
    }
    /// Permanently deletes a stored session through the agent's own interface. The session is
    /// not attached in Verre.
    async fn delete(&self, _native_id: &str, _cwd: Option<&Path>) -> Result<()> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "This agent has no way to delete a session",
        ))
    }
    async fn has_native_name(&self, _native_id: &str) -> Result<bool> {
        Ok(true)
    }

    /// Asks the agent, in an isolated side request that does not enter or persist to the
    /// conversation, for a short title summarizing the opening prompt.
    async fn suggest_title(&self, _native_id: &str, _prompt: &str) -> Result<String> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "This agent cannot suggest a title",
        ))
    }
    async fn shutdown(&self);
}

const TITLE_INPUT_MAX_CHARS: usize = 2_000;

/// Formats the user's opening message into a short, self-contained prompt for automatic titling.
/// Returns `None` when the message contains no text.
pub fn title_prompt(first_message: &str) -> Option<String> {
    let trimmed = first_message.trim();
    if trimmed.is_empty() {
        return None;
    }
    let excerpt = truncate_title_input(trimmed, TITLE_INPUT_MAX_CHARS);
    Some(format!(
        "Write a short title (at most 8 words, or 18 CJK characters) summarizing the user's \
         request below, in the same language the user wrote in. Reply with the title only—no \
         quotes, no prefix, no trailing punctuation, and do not use tools.\n\n\
         User message:\n{excerpt}"
    ))
}

fn truncate_title_input(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    const MARKER: &str = "\n[...]\n";
    let budget = max_chars.saturating_sub(MARKER.chars().count());
    let head_len = budget * 3 / 4;
    let tail_len = budget - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total.saturating_sub(tail_len)).collect();
    format!("{head}{MARKER}{tail}")
}

/// An empty temporary directory removed on drop, used to keep isolated side requests out of the
/// user's project workspace.
pub struct EphemeralDir(PathBuf);

impl EphemeralDir {
    pub fn create(prefix: &str) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir();
        let pid = std::process::id();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for _ in 0..32 {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("{prefix}-{pid}-{stamp:x}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Could not create temporary directory",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for EphemeralDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The first line of a suggested title, without quotes, a `Title:` label or trailing full stop,
/// and at most 80 characters. `None` when nothing is left.
pub fn clean_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let line = line
        .strip_prefix("Title:")
        .or_else(|| line.strip_prefix("title:"))
        .or_else(|| line.strip_prefix("标题:"))
        .or_else(|| line.strip_prefix("标题："))
        .unwrap_or(line)
        .trim();
    let line = plain_title(line);
    let mut line = line.as_str();
    loop {
        let next = line
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*' | '“' | '”' | '「' | '」'))
            .trim_end_matches(['.', '。'])
            .trim();
        if next == line {
            break;
        }
        line = next;
    }
    let title: String = line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    (!title.is_empty()).then_some(title)
}

#[async_trait]
pub trait Session: Send + Sync + 'static {
    fn native_id(&self) -> &str;
    fn initial_options(&self) -> Option<AgentOptions> {
        None
    }
    fn current_options(&self) -> Option<Vec<ConfigOption>> {
        None
    }
    fn can_send_during_turn(&self, _content: &[ContentBlock], awaiting_input: bool) -> bool {
        !awaiting_input
    }
    /// Whether the agent has answered everything it was asked and goes on by itself, so that a new
    /// message starts a turn rather than waiting for one.
    fn works_unasked(&self) -> bool {
        false
    }
    /// Whether the agent can attach this session again once it is released. A session that cannot
    /// is only ever released by the user.
    fn resumable(&self) -> bool {
        true
    }
    async fn send(&self, content: Vec<ContentBlock>) -> Result<()>;
    async fn interrupt(&self) -> Result<()>;
    async fn set_option(&self, option_id: &str, value: &str) -> Result<Vec<ConfigOption>>;
    async fn respond(&self, request_id: &str, resolution: RequestResolution) -> Result<()>;
    async fn rewind_files(
        &self,
        _user_message_id: &str,
        _dry_run: bool,
    ) -> Result<RewindFilesResult> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "Agent does not support file rewind",
        ))
    }
    /// Answers from the session's context through the agent's own side-question call. The exchange
    /// never enters the conversation, and a running turn continues. `earlier` holds the thread's
    /// previous side questions, for agents whose call takes them.
    async fn side_question(&self, _question: &str, _earlier: &[SideAnswer]) -> Result<String> {
        Err(AgentError::new(
            ErrorCode::BadRequest,
            "Agent does not support side questions",
        ))
    }
    async fn detach(&self);
    fn wire_log(&self) -> Arc<WireLog>;
    /// Live descendants that appeared after the runtime began processing prompts.
    fn background_processes(&self) -> usize {
        0
    }
}

#[cfg(test)]
#[test]
fn suggested_titles_keep_one_plain_line() {
    assert_eq!(
        clean_title("\n  \"Fix the login flow.\"\nExtra").as_deref(),
        Some("Fix the login flow")
    );
    assert_eq!(
        clean_title("Title: **Refactor   storage**").as_deref(),
        Some("Refactor storage")
    );
    assert_eq!(
        clean_title("标题：「修复登录」。").as_deref(),
        Some("修复登录")
    );
    assert_eq!(clean_title(" \n\"\" ").as_deref(), None);
    assert_eq!(
        clean_title(&"word ".repeat(40)).unwrap().chars().count(),
        80
    );
}

#[cfg(test)]
#[test]
fn title_prompt_trims_and_preserves_head_and_tail() {
    assert!(title_prompt("   \n\t ").is_none());
    let short = title_prompt("G:\\path\\dir\nTranscribe these files").unwrap();
    assert!(short.contains("G:\\path\\dir\nTranscribe these files"));
    let long = format!("HEAD_START {} TAIL_END", "x".repeat(3_000));
    let built = title_prompt(&long).unwrap();
    assert!(built.contains("HEAD_START"));
    assert!(built.contains("TAIL_END"));
    assert!(built.contains("\n[...]\n"));
}

#[cfg(test)]
#[test]
fn ephemeral_dir_is_created_empty_and_removed_on_drop() {
    let dir = EphemeralDir::create("verre-test").unwrap();
    let path = dir.path().to_path_buf();
    assert!(path.is_dir());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    drop(dir);
    assert!(!path.exists());
}
