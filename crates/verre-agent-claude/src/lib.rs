use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use serde_json::Value;
use verre_agent_api::{
    async_trait, gateway_origin,
    process::{Process, SpawnSpec},
    Agent, AgentError, AgentOptions, EphemeralDir, EventSink, Result, Session, SessionPage,
    StartRequest, Transcript, WireLog,
};
use verre_proto::{
    rpc::{AuthenticateResult, ErrorCode},
    AgentAuth, AgentCapabilities, AgentInfo, AgentKind, AuthState,
};

mod context;
mod events;
mod history;
mod process_env;
mod session;

pub use history::read_session_record;
use session::{ClaudeSession, LaunchConfig, LaunchMode};

const NO_HOOKS: &str = r#"{"disableAllHooks":true}"#;
const TITLE_TIMEOUT: Duration = Duration::from_secs(45);

pub struct ClaudeAgent {
    spec: Option<SpawnSpec>,
    projects: PathBuf,
    dangerous_rm_timeout: Duration,
    sessions: Mutex<Vec<Weak<ClaudeSession>>>,
}

impl Default for ClaudeAgent {
    fn default() -> Self {
        let home =
            env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        let name = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        let executable = env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
            .chain(home.iter().map(|home| home.join(".local/bin")))
            .map(|dir| dir.join(name))
            .find(|path| path.is_absolute() && path.is_file());
        let config = env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".claude")));
        Self {
            spec: executable.map(SpawnSpec::new),
            projects: config.map(|dir| dir.join("projects")).unwrap_or_default(),
            dangerous_rm_timeout: session::DANGEROUS_RM_TIMEOUT,
            sessions: Mutex::default(),
        }
    }
}

impl ClaudeAgent {
    pub fn new(executable: impl Into<PathBuf>, projects: impl Into<PathBuf>) -> Self {
        Self::from_spec(Some(SpawnSpec::new(executable)), projects)
    }

    pub fn from_spec(spec: Option<SpawnSpec>, projects: impl Into<PathBuf>) -> Self {
        Self {
            spec,
            projects: projects.into(),
            dangerous_rm_timeout: session::DANGEROUS_RM_TIMEOUT,
            sessions: Mutex::default(),
        }
    }

    #[doc(hidden)]
    pub fn with_dangerous_rm_timeout(mut self, timeout: Duration) -> Self {
        self.dangerous_rm_timeout = timeout;
        self
    }

    fn spawn_spec(&self) -> Result<&SpawnSpec> {
        self.spec.as_ref().ok_or_else(|| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                "Claude Code executable not found",
            )
        })
    }

    fn live(&self, native_id: &str) -> Option<Arc<ClaudeSession>> {
        let mut sessions = self.sessions.lock().unwrap();
        let mut found = None;
        sessions.retain(|weak| match weak.upgrade() {
            Some(session) => {
                if session.native_id() == native_id {
                    found = Some(session);
                }
                true
            }
            None => false,
        });
        found
    }

    fn anthropic_base_url(&self) -> Option<String> {
        const KEY: &str = "ANTHROPIC_BASE_URL";
        if let Some(value) = self
            .spec
            .as_ref()
            .and_then(|spec| process_env::get_env_value(&spec.env, KEY))
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
        let config_dir = self
            .spec
            .as_ref()
            .and_then(|spec| process_env::resolve_config_dir(spec, &self.projects))
            .or_else(|| {
                let fallback = SpawnSpec::new("claude");
                process_env::resolve_config_dir(&fallback, &self.projects)
            });
        let settings = process_env::read_native_settings(config_dir.as_deref());
        if let Some(value) = process_env::get_settings_env(&settings.env, KEY)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
        env::var_os(KEY)
            .as_deref()
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    fn custom_endpoint(&self) -> bool {
        self.anthropic_base_url()
            .as_deref()
            .and_then(|url| gateway_origin(url, &["api.anthropic.com"]))
            .is_some()
    }

    async fn launch(
        &self,
        id: String,
        cwd: Option<PathBuf>,
        mode: LaunchMode,
        choices: BTreeMap<String, String>,
        sink: EventSink,
    ) -> Result<Arc<ClaudeSession>> {
        let session = ClaudeSession::launch(
            self.spawn_spec()?.clone(),
            LaunchConfig {
                projects: &self.projects,
                id,
                cwd,
                mode,
                choices,
                dangerous_rm_timeout: self.dangerous_rm_timeout,
            },
            sink,
        )?;
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.retain(|session| session.strong_count() > 0);
            sessions.push(Arc::downgrade(&session));
        }
        if let Err(error) = session.initialize().await {
            session.detach().await;
            return Err(error);
        }
        Ok(session)
    }

    async fn resume(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        options: BTreeMap<String, String>,
        sink: EventSink,
    ) -> Result<Arc<ClaudeSession>> {
        history::validate_id(native_id)?;
        let root = self.projects.clone();
        let id = native_id.to_owned();
        let stored = disk(move || history::original_cwd(&root, &id)).await?;
        let cwd = stored
            .or_else(|| cwd.map(Path::to_path_buf))
            .ok_or_else(|| {
                AgentError::new(
                    ErrorCode::NotResumable,
                    "Claude session has no known working directory",
                )
            })?;
        self.launch(
            native_id.to_owned(),
            Some(cwd),
            LaunchMode::Resume,
            options,
            sink,
        )
        .await
    }

    async fn probe(
        &self,
        cwd: Option<&Path>,
        selected: &BTreeMap<String, String>,
    ) -> Result<(Value, AgentOptions)> {
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
        let mut spec = self.spawn_spec()?.clone();
        if !spec
            .args
            .iter()
            .any(|arg| arg == "--no-session-persistence")
        {
            spec.args.push("--no-session-persistence".into());
        }
        // No conversation starts here, so the user's SessionStart hooks must neither run nor hold it up.
        spec.args.push("--settings".into());
        spec.args.push(NO_HOOKS.into());
        let session = ClaudeSession::launch(
            spec,
            LaunchConfig {
                projects: &self.projects,
                id: uuid()?,
                cwd: cwd.map(Path::to_path_buf),
                mode: LaunchMode::New,
                choices: BTreeMap::new(),
                dangerous_rm_timeout: self.dangerous_rm_timeout,
            },
            sink,
        )?;
        if let Err(error) = session.initialize_probe().await {
            session.detach().await;
            return Err(error);
        }
        let metadata = session.metadata(selected);
        session.detach().await;
        Ok(metadata)
    }
}

#[async_trait]
impl Agent for ClaudeAgent {
    fn id(&self) -> &str {
        "claude"
    }

    fn snapshot(&self) -> Option<AgentInfo> {
        let base_url = self.anthropic_base_url();
        let installed = self
            .spec
            .as_ref()
            .is_some_and(|spec| spec.program.is_file());
        Some(AgentInfo {
            id: self.id().into(),
            name: "Claude Code".into(),
            kind: AgentKind::Claude,
            installed,
            path: self
                .spec
                .as_ref()
                .map(|spec| spec.program.display().to_string()),
            version: None,
            auth: account_info(None, base_url.as_deref(), false),
            capabilities: AgentCapabilities {
                image_input: true,
                mid_turn_input: true,
                resume: true,
                list_sessions: true,
                fork: verre_proto::ForkCapabilities {
                    whole: true,
                    at_turn: true,
                },
                history_edit: self.history_edit_capabilities(),
                side_question: true,
                side_question_history: true,
                mention_targets: false,
                session_management: session_management(),
            },
            error: (!installed).then(|| "Claude Code executable not found".into()),
            rate_limits: Vec::new(),
            rate_limits_updated_at: None,
            rate_limits_source: None,
            rate_limits_external: false,
        })
    }

    async fn info(&self) -> AgentInfo {
        let probe = self
            .probe(None, &BTreeMap::new())
            .await
            .map(|(initialize, _)| initialize);
        let reply = probe.as_ref().ok();
        let account = reply.and_then(|reply| reply.get("account"));
        let error = probe.as_ref().err();
        let auth_required = error.is_some_and(|error| error.code == ErrorCode::AuthRequired);
        let base_url = self.anthropic_base_url();
        AgentInfo {
            id: self.id().into(),
            name: "Claude Code".into(),
            kind: AgentKind::Claude,
            installed: self
                .spec
                .as_ref()
                .is_some_and(|spec| spec.program.is_file()),
            path: self
                .spec
                .as_ref()
                .map(|spec| spec.program.display().to_string()),
            version: reply_version(reply),
            auth: account_info(account, base_url.as_deref(), auth_required),
            capabilities: AgentCapabilities {
                image_input: true,
                mid_turn_input: true,
                resume: true,
                list_sessions: true,
                fork: verre_proto::ForkCapabilities {
                    whole: true,
                    at_turn: true,
                },
                history_edit: self.history_edit_capabilities(),
                side_question: true,
                side_question_history: true,
                mention_targets: false,
                session_management: session_management(),
            },
            error: error
                .filter(|_| !auth_required)
                .map(|error| error.message.clone()),
            rate_limits: Vec::new(),
            rate_limits_updated_at: None,
            rate_limits_source: None,
            rate_limits_external: false,
        }
    }

    fn history_edit_capabilities(&self) -> verre_proto::HistoryEditCapabilities {
        verre_proto::HistoryEditCapabilities {
            rollback_conversation: true,
            rewind_files: true,
            preview_rewind_files: true,
        }
    }

    async fn rollback_conversation(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        before_turn_id: &str,
        last_seen_user_message_id: &str,
    ) -> Result<()> {
        history::validate_id(before_turn_id)
            .map_err(|_| bad_request("Invalid Claude message ID"))?;
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
        let session = self.resume(native_id, cwd, BTreeMap::new(), sink).await?;
        let (root, id) = (self.projects.clone(), native_id.to_owned());
        let rewound = match disk(move || history::latest_user_rows(&root, &id)).await {
            Ok(newest)
                if newest
                    .first()
                    .is_some_and(|id| id == last_seen_user_message_id) =>
            {
                session.rewind_conversation(before_turn_id, &newest).await
            }
            Ok(_) => Err(bad_request(
                "The conversation changed. Reopen the message and try again",
            )),
            Err(error) => Err(error),
        };
        session.finish().await;
        rewound?;
        let (root, id) = (self.projects.clone(), native_id.to_owned());
        let target = before_turn_id.to_owned();
        if disk(move || history::was_rewound(&root, &id, &target)).await? {
            Ok(())
        } else {
            Err(AgentError::new(
                ErrorCode::Internal,
                "Claude Code closed before it saved the change. The conversation is unchanged.",
            ))
        }
    }

    async fn authenticate(&self, _method_id: &str) -> Result<AuthenticateResult> {
        Err(AgentError::new(
            ErrorCode::AuthRequired,
            "Sign in using Claude Code's native terminal: claude auth login",
        ))
    }

    async fn options(
        &self,
        cwd: Option<&Path>,
        selected: &BTreeMap<String, String>,
    ) -> Result<AgentOptions> {
        self.probe(cwd, selected).await.map(|(_, options)| options)
    }

    async fn list(&self, _cursor: Option<String>) -> Result<SessionPage> {
        let root = self.projects.clone();
        Ok(SessionPage {
            incomplete: false,
            sessions: disk(move || history::list(&root)).await?,
            next_cursor: None,
        })
    }

    async fn read(&self, native_id: &str, _cwd: Option<&Path>) -> Result<Transcript> {
        let root = self.projects.clone();
        let id = native_id.to_owned();
        let live = self.live(native_id);
        let spec = self
            .spec
            .clone()
            .unwrap_or_else(|| SpawnSpec::new("claude"));
        disk(move || {
            let windows = match live {
                Some(session) => session.context_windows(),
                None => {
                    let dir = process_env::resolve_config_dir(&spec, &root);
                    let settings = process_env::read_native_settings(dir.as_deref());
                    settings.context_windows(&spec)
                }
            };
            history::read(&root, &id, windows)
        })
        .await
    }

    async fn start(&self, req: StartRequest, sink: EventSink) -> Result<Arc<dyn Session>> {
        let launch = self.launch(uuid()?, Some(req.cwd), LaunchMode::New, req.options, sink);
        let session = req.gate.unless_cancelled(launch).await?;
        session.track_context();
        let sent = match req.gate.commit() {
            Ok(()) => session.send(req.content).await,
            Err(cancelled) => Err(cancelled),
        };
        if let Err(error) = sent {
            session.detach().await;
            return Err(error);
        }
        Ok(session)
    }

    async fn attach(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        sink: EventSink,
    ) -> Result<Arc<dyn Session>> {
        self.attach_with_options(native_id, cwd, BTreeMap::new(), sink)
            .await
    }

    fn resume_option_at_launch(&self, id: &str) -> bool {
        matches!(id, "effort" | "model" | "mode" | "speed")
    }

    fn retry_option_on_resume(&self, id: &str, error: &AgentError) -> bool {
        matches!(id, "effort" | "speed")
            && error.code == ErrorCode::BadRequest
            && error.message == "Unsupported control request subtype: apply_flag_settings"
    }

    async fn attach_with_options(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        options: BTreeMap<String, String>,
        sink: EventSink,
    ) -> Result<Arc<dyn Session>> {
        let session = self.resume(native_id, cwd, options, sink).await?;
        session.track_context();
        Ok(session)
    }

    async fn fork(
        &self,
        native_id: &str,
        cwd: Option<&Path>,
        turn_id: Option<&str>,
        sink: EventSink,
    ) -> Result<Arc<dyn Session>> {
        history::validate_id(native_id)?;
        let at_message_id = turn_id
            .map(|id| history::validate_id(id).map(|()| id.to_owned()))
            .transpose()?;
        let root = self.projects.clone();
        let id = native_id.to_owned();
        let stored = disk(move || history::original_cwd(&root, &id)).await?;
        let cwd = stored
            .or_else(|| cwd.map(Path::to_path_buf))
            .ok_or_else(|| {
                AgentError::new(
                    ErrorCode::NotResumable,
                    "Claude session has no known working directory",
                )
            })?;
        let session = self
            .launch(
                uuid()?,
                Some(cwd),
                LaunchMode::Fork {
                    source_id: native_id.to_owned(),
                    at_message_id,
                },
                BTreeMap::new(),
                sink,
            )
            .await?;
        session.track_context();
        Ok(session)
    }

    /// Renames a live session through Claude's `rename_session` control request, or falls back to
    /// its local `/rename` command on a detached session (no model request in either case).
    async fn rename(&self, native_id: &str, cwd: Option<&Path>, title: &str) -> Result<()> {
        history::validate_id(native_id)?;
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Err(bad_request("Enter a name"));
        }
        if let Some(session) = self.live(native_id) {
            return session.rename(&title).await;
        }
        let root = self.projects.clone();
        let id = native_id.to_owned();
        let stored = disk(move || history::original_cwd(&root, &id)).await?;
        let mut spec = self.spawn_spec()?.clone();
        spec.cwd = Some(
            stored
                .or_else(|| cwd.map(Path::to_path_buf))
                .ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::NotResumable,
                        "Claude session has no known working directory",
                    )
                })?,
        );
        spec.args = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--resume",
            native_id,
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        process_env::prepare_spawn_env(&mut spec, &self.projects, false);
        let (process, mut stdout) =
            Process::spawn(spec, Arc::new(WireLog::new(0))).map_err(|error| {
                AgentError::new(
                    ErrorCode::AgentUnavailable,
                    format!("Could not start Claude Code: {error}"),
                )
            })?;
        let command = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": format!("/rename {title}")},
        });
        let renamed = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            process.send_line(command.to_string()).await.ok()?;
            process.close_stdin();
            let mut renamed = false;
            while let Some(line) = stdout.recv().await {
                let row: Value = serde_json::from_str(&line.ok()?).unwrap_or_default();
                match (string(&row, "type"), string(&row, "subtype")) {
                    (Some("system"), Some("session_title_changed")) => renamed = true,
                    (Some("result"), _) => return Some(renamed),
                    _ => {}
                }
            }
            Some(renamed)
        })
        .await
        .ok()
        .flatten();
        if renamed.is_none() {
            let _ = process.kill().await;
        } else {
            let _ = process.wait().await;
        }
        match renamed {
            Some(true) => Ok(()),
            Some(false) => Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "Claude Code did not confirm the new name",
            )),
            None => Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "Claude Code did not finish renaming the session",
            )),
        }
    }

    fn manages_attached_sessions(&self) -> bool {
        true
    }

    async fn has_native_name(&self, native_id: &str) -> Result<bool> {
        history::validate_id(native_id)?;
        if self
            .live(native_id)
            .is_some_and(|session| session.has_native_title())
        {
            return Ok(true);
        }
        let root = self.projects.clone();
        let id = native_id.to_owned();
        disk(move || history::has_native_name(&root, &id)).await
    }

    async fn suggest_title(&self, native_id: &str, prompt: &str) -> Result<String> {
        let request = verre_agent_api::title_prompt(prompt)
            .ok_or_else(|| bad_request("No prompt text to title"))?;
        let base = self.spawn_spec()?.clone();
        let model = (!self.custom_endpoint())
            .then(|| {
                self.live(native_id)
                    .and_then(|session| session.title_model())
            })
            .flatten();
        let strict_mcp = !has_managed_mcp_config();
        let first = run_claude_title(
            &base,
            &self.projects,
            &request,
            model.as_deref(),
            strict_mcp,
        )
        .await;
        match first {
            Ok(title) => Ok(title),
            Err(_) if model.is_some() => {
                run_claude_title(&base, &self.projects, &request, None, strict_mcp).await
            }
            Err(error) => Err(error),
        }
    }

    async fn shutdown(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        for session in sessions.into_iter().filter_map(|session| session.upgrade()) {
            session.detach().await;
        }
    }
}

fn session_management() -> verre_proto::SessionManagement {
    verre_proto::SessionManagement {
        rename: true,
        auto_title: true,
        resume_command: Some(vec!["claude".into(), "--resume".into(), "{id}".into()]),
        ..Default::default()
    }
}

fn has_managed_mcp_config() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new("/Library/Application Support/ClaudeCode/managed-mcp.json").is_file()
    }
    #[cfg(target_os = "windows")]
    {
        let mut candidates = vec![PathBuf::from(
            r"C:\Program Files\ClaudeCode\managed-mcp.json",
        )];
        if let Some(dir) = env::var_os("PROGRAMDATA") {
            candidates.push(
                PathBuf::from(dir)
                    .join("ClaudeCode")
                    .join("managed-mcp.json"),
            );
        }
        candidates.into_iter().any(|path| path.is_file())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Path::new("/etc/claude-code/managed-mcp.json").is_file()
    }
}

async fn run_claude_title(
    base: &SpawnSpec,
    projects: &Path,
    prompt: &str,
    model: Option<&str>,
    strict_mcp: bool,
) -> Result<String> {
    let dir = EphemeralDir::create("verre-claude-title").map_err(|error| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Could not prepare Claude title workspace: {error}"),
        )
    })?;
    let settings_path = dir.path().join("settings.json");
    std::fs::write(&settings_path, NO_HOOKS).map_err(io_error)?;
    let mut spec = SpawnSpec {
        program: base.program.clone(),
        args: [
            "-p",
            "--output-format",
            "json",
            "--no-session-persistence",
            "--tools",
            "",
            "--disable-slash-commands",
            "--permission-mode",
            "dontAsk",
        ]
        .into_iter()
        .map(Into::into)
        .collect(),
        cwd: Some(dir.path().to_path_buf()),
        env: base.env.clone(),
        env_remove: base.env_remove.clone(),
    };
    process_env::prepare_spawn_env(&mut spec, projects, false);
    spec.args.push("--settings".into());
    spec.args.push(settings_path.as_os_str().to_os_string());
    if strict_mcp {
        spec.args.push("--strict-mcp-config".into());
    }
    if let Some(model) = model {
        spec.args.push("--model".into());
        spec.args.push(model.into());
    }
    let (process, mut stdout) =
        Process::spawn(spec, Arc::new(WireLog::new(0))).map_err(|error| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Could not start Claude Code for title: {error}"),
            )
        })?;
    let mut collected = String::new();
    let outcome = tokio::time::timeout(TITLE_TIMEOUT, async {
        for line in prompt.lines() {
            process.send_line(line).await.map_err(io_error)?;
        }
        process.close_stdin();
        while let Some(line) = stdout.recv().await {
            let line = line.map_err(io_error)?;
            if !collected.is_empty() {
                collected.push('\n');
            }
            collected.push_str(&line);
        }
        let status = process.wait().await.map_err(io_error)?;
        if !status.success() {
            let detail = claude_json_error(&collected).unwrap_or_default();
            let detail = if detail.is_empty() {
                process.exit_detail().await
            } else {
                format!(": {detail}")
            };
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Claude Code title request failed{detail}"),
            ));
        }
        Ok(())
    })
    .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = process.kill().await;
            return Err(error);
        }
        Err(_) => {
            let _ = process.kill().await;
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "Claude Code title request timed out",
            ));
        }
    }
    parse_claude_title(&collected)
}

fn claude_json_error(stdout: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(stdout.trim()).ok()?;
    let rows: Vec<&Value> = match parsed.as_array() {
        Some(items) => items.iter().collect(),
        None => vec![&parsed],
    };
    rows.into_iter().rev().find_map(|row| {
        if row["is_error"] != true {
            return None;
        }
        string(row, "result")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let errors: Vec<&str> = row["errors"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.starts_with("[ede_diagnostic]"))
                    .collect();
                (!errors.is_empty()).then(|| errors.join("; "))
            })
    })
}

fn parse_claude_title(stdout: &str) -> Result<String> {
    if let Some(error) = claude_json_error(stdout) {
        return Err(AgentError::new(ErrorCode::AgentUnavailable, error));
    }
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            "Claude Code returned invalid title output",
        )
    })?;
    let rows: Vec<&Value> = match parsed.as_array() {
        Some(items) => items.iter().collect(),
        None => vec![&parsed],
    };
    let text = rows
        .into_iter()
        .rev()
        .find_map(|row| {
            (string(row, "type") == Some("result") || rows_has_single_result(row))
                .then(|| string(row, "result"))
                .flatten()
        })
        .ok_or_else(|| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                "Claude Code returned an empty title",
            )
        })?;
    verre_agent_api::clean_title(text).ok_or_else(|| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            "Claude Code returned an empty title",
        )
    })
}

fn rows_has_single_result(row: &Value) -> bool {
    row.get("result").is_some_and(Value::is_string) && row["is_error"] != true
}

fn account_info(account: Option<&Value>, base_url: Option<&str>, auth_required: bool) -> AgentAuth {
    let account = account.unwrap_or(&Value::Null);
    let label = string(account, "subscriptionType").map(|label| {
        match label.to_ascii_lowercase().as_str() {
            "pro" => "Claude Pro",
            "max" => "Claude Max",
            "team" => "Claude Team",
            "enterprise" => "Claude Enterprise",
            "free" => "Claude Free",
            _ => label,
        }
        .to_owned()
    });
    let endpoint = base_url.and_then(|url| gateway_origin(url, &["api.anthropic.com"]));
    let provider = string(account, "apiProvider")
        .filter(|provider| !provider.is_empty() && *provider != "firstParty")
        .map(|provider| {
            match provider {
                "bedrock" => "Bedrock",
                "vertex" => "Vertex AI",
                "foundry" => "Foundry",
                _ => provider,
            }
            .to_owned()
        })
        .or_else(|| endpoint.as_ref().map(|_| "custom".into()));
    let signed_out = account["tokenSource"] == "none"
        && string(account, "apiKeySource").is_none_or(|source| source == "none");
    let state = if auth_required {
        AuthState::Required
    } else if label.is_some() || provider.is_some() {
        AuthState::Ok
    } else if signed_out {
        AuthState::Required
    } else {
        AuthState::Unknown
    };
    AgentAuth {
        state,
        methods: Vec::new(),
        account: label,
        provider,
        endpoint,
    }
}

#[test]
fn parse_claude_title_handles_objects_arrays_and_errors() {
    assert_eq!(
        parse_claude_title(
            r#"{"type":"result","is_error":false,"result":"  \"Fix login flow\"  "}"#
        )
        .unwrap(),
        "Fix login flow"
    );
    assert_eq!(
        parse_claude_title(
            r#"[{"type":"system","subtype":"init"},{"type":"result","is_error":false,"result":"标题：排查标题超时"}]"#
        )
        .unwrap(),
        "排查标题超时"
    );
    let err = parse_claude_title(
        r#"{"type":"result","is_error":true,"result":"","errors":["[ede_diagnostic] noise","Model not found"]}"#,
    )
    .unwrap_err();
    assert!(err.message.contains("Model not found"));
    assert!(!err.message.contains("ede_diagnostic"));
    assert!(parse_claude_title(r#"{"type":"result","is_error":false,"result":"   "}"#).is_err());
    assert!(parse_claude_title("not json").is_err());
}

#[test]
fn subscription_provider_and_gateway_are_independent() {
    use serde_json::json;
    let account = json!({"subscriptionType": "pro", "apiProvider": "vertex"});
    let gateway = "https://user:secret@gateway.example:8443/v1?secret=yes#token";
    let auth = account_info(Some(&account), Some(gateway), false);
    assert_eq!(auth.account.as_deref(), Some("Claude Pro"));
    assert_eq!(auth.provider.as_deref(), Some("Vertex AI"));
    assert_eq!(
        auth.endpoint.as_deref(),
        Some("https://gateway.example:8443")
    );
    assert_eq!(auth.state, AuthState::Ok);
    let first_party = json!({"apiProvider": "firstParty"});
    let auth = account_info(Some(&first_party), Some(gateway), false);
    assert_eq!(auth.provider.as_deref(), Some("custom"));
    assert_eq!(auth.state, AuthState::Ok);
    let official = account_info(
        Some(&first_party),
        Some("https://api.anthropic.com/v1"),
        false,
    );
    assert_eq!(official.provider, None);
    assert_eq!(official.endpoint, None);
    assert_eq!(
        account_info(None, Some(gateway), true).state,
        AuthState::Required
    );
}

#[test]
fn only_an_account_with_no_token_and_no_key_needs_sign_in() {
    use serde_json::json;
    let state = |account: Value, base_url: Option<&str>| {
        account_info(Some(&account), base_url, false).state
    };
    let signed_out = json!({"tokenSource": "none", "apiProvider": "firstParty"});
    assert_eq!(state(signed_out.clone(), None), AuthState::Required);
    assert_eq!(
        state(signed_out, Some("https://gateway.example")),
        AuthState::Ok
    );
    assert_eq!(
        state(
            json!({"tokenSource": "none", "apiKeySource": "none", "apiProvider": "firstParty"}),
            None
        ),
        AuthState::Required
    );
    for signed_in in [
        json!({"subscriptionType": "pro", "apiProvider": "firstParty"}),
        json!({"tokenSource": "none", "apiKeySource": "ANTHROPIC_API_KEY", "apiProvider": "firstParty"}),
        json!({"tokenSource": "none", "apiKeySource": "apiKeyHelper"}),
        json!({"tokenSource": "ANTHROPIC_AUTH_TOKEN", "apiProvider": "firstParty"}),
        json!({"tokenSource": "CLAUDE_CODE_OAUTH_TOKEN", "apiProvider": "firstParty"}),
        json!({"apiProvider": "bedrock"}),
        json!({"tokenSource": "none", "apiProvider": "gateway"}),
    ] {
        assert_ne!(
            state(signed_in.clone(), None),
            AuthState::Required,
            "{signed_in}"
        );
    }
    assert_eq!(
        state(json!({"apiProvider": "firstParty"}), None),
        AuthState::Unknown
    );
}
fn reply_version(reply: Option<&Value>) -> Option<String> {
    reply
        .and_then(|reply| string(reply, "claude_code_version"))
        .map(str::to_owned)
}

async fn disk<T: Send + 'static>(read: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|error| AgentError::new(ErrorCode::Internal, error.to_string()))?
}

fn string<'value>(value: &'value Value, key: &str) -> Option<&'value str> {
    value.get(key)?.as_str()
}

fn bad_request(message: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::BadRequest, message)
}

fn io_error(error: io::Error) -> AgentError {
    AgentError::new(ErrorCode::Internal, error.to_string())
}

fn uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| AgentError::new(ErrorCode::Internal, error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    use std::fmt::Write;
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        write!(id, "{byte:02x}").unwrap();
    }
    Ok(id)
}
