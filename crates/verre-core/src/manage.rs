//! Renaming, archiving and deleting sessions through each agent's own interface. What an agent
//! keeps no record of stays in Verre's overlay, and clients say so from
//! `AgentCapabilities.sessionManagement`.

use std::{
    path::Path,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use verre_agent_api::{Agent, Result};
use verre_proto::{
    rpc::{ErrorCode, ProjectArchiveParams, ProjectArchiveResult, ThreadUpdateParams},
    SessionManagement, ThreadSummary,
};

use crate::{internal, not_found, service::Core};

impl Core {
    fn known_summary(&self, id: &str) -> Result<ThreadSummary> {
        if let Some(actor) = self.sessions.get(id) {
            return Ok(actor.summary());
        }
        self.store
            .get(id)?
            .ok_or_else(|| not_found("Unknown thread"))
    }

    fn management(agent: &dyn Agent) -> SessionManagement {
        agent
            .snapshot()
            .map(|info| info.capabilities.session_management)
            .unwrap_or_default()
    }

    /// Releases the thread's live session, unless a turn or background work still needs it.
    async fn release_for_change(&self, id: &str) -> Result<()> {
        match self.sessions.get(id) {
            Some(actor) if actor.is_live() => actor.detach(false).await,
            _ => Ok(()),
        }
    }

    /// `threads.update`. A new name or archive state goes to the agent's own records first when
    /// the agent keeps them, so the agent's own app shows the same; Verre's overlay follows.
    pub(crate) async fn update_thread_everywhere(
        self: &Arc<Self>,
        params: ThreadUpdateParams,
    ) -> Result<ThreadSummary> {
        let _change = self.history_edits.write().await;
        self.apply_thread_update(params).await
    }

    async fn apply_thread_update(
        self: &Arc<Self>,
        mut params: ThreadUpdateParams,
    ) -> Result<ThreadSummary> {
        let title = params
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let mut native_changed = false;
        let mut native_id_changed = None;
        if title.is_some() || params.archived.is_some() {
            let summary = self.known_summary(&params.thread_id)?;
            let registry = self.registry();
            if let Ok(agent) = registry.get(&summary.agent_id) {
                let manage = Self::management(agent.as_ref());
                let rename = title.as_deref().filter(|_| manage.rename);
                let archive = params.archived.filter(|_| manage.archive);
                if rename.is_some() || archive.is_some() {
                    self.check_agent_enabled(&summary.agent_id)?;
                    if archive.is_some() || !agent.manages_attached_sessions() {
                        self.release_for_change(&summary.id).await?;
                    }
                    let cwd = summary.cwd.as_deref().map(Path::new);
                    if let Some(title) = rename {
                        let renamed = self
                            .user_agent_call_on(&registry, &summary.agent_id, || {
                                agent.rename(&summary.native_id, cwd, title)
                            })
                            .await;
                        match renamed {
                            Ok(()) => {}
                            Err(error)
                                if agent.manages_attached_sessions()
                                    && error.message.starts_with("Unsupported control request") =>
                            {
                                self.release_for_change(&summary.id).await?;
                                self.user_agent_call_on(&registry, &summary.agent_id, || {
                                    agent.rename(&summary.native_id, cwd, title)
                                })
                                .await?;
                            }
                            Err(error) => return Err(error),
                        }
                        self.store.set_native_title(&summary.id, title)?;
                        self.session_change_gen.fetch_add(1, Ordering::AcqRel);
                        if self.home.read_state(|state| {
                            state
                                .threads
                                .get(&summary.id)
                                .is_some_and(|o| o.title.is_some() || o.title_base.is_some())
                        }) {
                            self.home.change_state(|state| {
                                if let Some(old) = state.threads.get_mut(&summary.id) {
                                    old.title = None;
                                    old.title_base = None;
                                }
                            })?;
                        }
                        if let Some(actor) = self.sessions.get(&summary.id) {
                            actor.set_native_title(title.to_owned());
                        }
                        params.title = None;
                        native_changed = true;
                        native_id_changed = Some(summary.id.clone());
                    }
                    if let Some(archived) = archive {
                        self.user_agent_call_on(&registry, &summary.agent_id, || {
                            agent.set_archived(&summary.native_id, cwd, archived)
                        })
                        .await?;
                        self.store.set_archived(&summary.id, archived)?;
                        self.session_change_gen.fetch_add(1, Ordering::AcqRel);
                        if self.home.read_state(|state| {
                            state
                                .threads
                                .get(&summary.id)
                                .is_some_and(|o| o.archived.is_some())
                        }) {
                            self.home.change_state(|state| {
                                if let Some(old) = state.threads.get_mut(&summary.id) {
                                    old.archived = None;
                                    old.archived_at = None;
                                }
                            })?;
                        }
                        if let Some(actor) = self.sessions.get(&summary.id) {
                            actor.refresh_listing();
                        }
                        self.project_refresh_requested
                            .store(true, Ordering::Release);
                        params.archived = None;
                        native_changed = true;
                        native_id_changed = Some(summary.id.clone());
                    }
                }
            }
        }
        if native_changed
            && params.title.is_none()
            && params.archived.is_none()
            && params.pinned.is_none()
        {
            let id = native_id_changed.as_deref().unwrap_or(&params.thread_id);
            let updated = self.overlay(self.known_summary(id)?);
            self.publish(verre_proto::rpc::ServerEvent::ThreadsUpserted {
                threads: vec![updated.clone()],
            });
            return Ok(updated);
        }
        self.update_thread(params)
    }

    pub(crate) async fn archive_project_threads_everywhere(
        self: &Arc<Self>,
        params: ProjectArchiveParams,
    ) -> Result<ProjectArchiveResult> {
        let core = Arc::clone(self);
        let (mut result, native) = tokio::task::spawn_blocking(move || -> Result<_> {
            let registry = core.registry();
            let (native, local): (Vec<_>, Vec<_>) =
                core.archive_candidates(params)?.into_iter().partition(|s| {
                    registry
                        .get(&s.agent_id)
                        .is_ok_and(|a| Self::management(a.as_ref()).archive)
                });
            Ok((core.archive_local(local)?, native))
        })
        .await
        .map_err(internal)??;
        for candidate in native {
            let _change = self.history_edits.write().await;
            let id = candidate.id;
            let attempt = async {
                let current = self.overlay(self.known_summary(&id)?);
                if current.pinned
                    || current.live
                    || current.archived
                    || current.updated_at != candidate.updated_at
                {
                    return Err(crate::bad_request("Conversation changed during archive"));
                }
                self.apply_thread_update(ThreadUpdateParams {
                    thread_id: id.clone(),
                    archived: Some(true),
                    title: None,
                    pinned: None,
                })
                .await
            }
            .await;
            match attempt {
                Ok(_) => result.archived_thread_ids.push(id),
                Err(error) => {
                    result.failures.insert(id, error.to_string());
                }
            }
        }
        result.archived_count = result.archived_thread_ids.len() as u32;
        Ok(result)
    }

    pub(crate) fn delete_children(&self, thread_id: &str) -> Result<Vec<String>> {
        let summary = self.known_summary(thread_id)?;
        let mut children = Vec::new();
        for (child, link) in self.store.children(thread_id)? {
            if link.confidence != verre_proto::LinkConfidence::Exact {
                continue;
            }
            if self
                .store
                .get(&child)?
                .is_some_and(|s| s.agent_id == summary.agent_id && s.internal)
            {
                children.push(child);
            }
        }
        children.sort();
        children.dedup();
        Ok(children)
    }

    pub(crate) async fn delete_thread(
        self: &Arc<Self>,
        thread_id: &str,
        confirmed: &[String],
    ) -> Result<()> {
        let _change = self.history_edits.write().await;
        let summary = self.known_summary(thread_id)?;
        self.check_agent_enabled(&summary.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&summary.agent_id)?;
        let children = self.delete_children(thread_id)?;
        let mut confirmed = confirmed.to_vec();
        confirmed.sort();
        confirmed.dedup();
        if children != confirmed {
            return Err(crate::bad_request(
                "Linked conversations changed. Check the deletion again.",
            ));
        }
        self.release_for_change(thread_id).await?;
        for child in &children {
            self.release_for_change(child).await?;
        }
        // Keep the parent available for retry if a child refuses deletion.
        for id in children
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(thread_id))
        {
            let native = self.known_summary(id)?;
            self.user_agent_call_on(&registry, &summary.agent_id, || {
                agent.delete(&native.native_id, native.cwd.as_deref().map(Path::new))
            })
            .await?;
            self.sessions.remove(id);
            let changes = self.store.remove(vec![id.to_owned()])?;
            self.session_change_gen.fetch_add(1, Ordering::AcqRel);
            self.publish_history(changes);
        }
        Ok(())
    }

    /// Immediately after a new session starts in Verre, asks its agent for a short title from the
    /// opening prompt in an isolated side request and saves it as the session's own name, unless
    /// the user named it meanwhile.
    pub(crate) fn request_title(
        self: &Arc<Self>,
        summary: ThreadSummary,
        prompt: String,
    ) -> tokio::task::JoinHandle<()> {
        self.request_title_with_delay(summary, prompt, Duration::from_secs(2))
    }

    fn request_title_with_delay(
        self: &Arc<Self>,
        summary: ThreadSummary,
        prompt: String,
        retry_delay: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let registry = core.registry();
            let Ok(agent) = registry.get(&summary.agent_id) else {
                return;
            };
            let named = |core: &Core| {
                core.home.read_state(|state| {
                    state
                        .threads
                        .get(&summary.id)
                        .is_some_and(|overlay| overlay.title.is_some())
                })
            };
            let result = async {
                let skip = || {
                    !core.home.settings().auto_title
                        || named(&core)
                        || core.sessions.get(&summary.id).is_none()
                };
                let has_name = || {
                    core.user_agent_call_on(&registry, &summary.agent_id, || {
                        agent.has_native_name(&summary.native_id)
                    })
                };
                if !agent.manages_attached_sessions() || skip() || has_name().await? || skip() {
                    return Ok(());
                }
                let mut attempt = 0u8;
                let title = loop {
                    match core
                        .user_agent_call_on(&registry, &summary.agent_id, || {
                            agent.suggest_title(&summary.native_id, &prompt)
                        })
                        .await
                    {
                        Ok(title) => break title,
                        Err(error)
                            if attempt == 0
                                && !matches!(
                                    error.code,
                                    ErrorCode::BadRequest | ErrorCode::AuthRequired
                                ) =>
                        {
                            attempt += 1;
                            tokio::time::sleep(retry_delay).await;
                            if skip() {
                                return Ok(());
                            }
                        }
                        Err(error) => return Err(error),
                    }
                };
                let _change = core.history_edits.write().await;
                if skip() || has_name().await? || skip() {
                    return Ok(());
                }
                let cwd = summary.cwd.as_deref().map(Path::new);
                core.user_agent_call_on(&registry, &summary.agent_id, || {
                    agent.rename(&summary.native_id, cwd, &title)
                })
                .await?;
                core.store.set_native_title(&summary.id, &title)?;
                core.session_change_gen.fetch_add(1, Ordering::AcqRel);
                if let Some(actor) = core.sessions.get(&summary.id) {
                    actor.set_native_title(title);
                }
                if let Ok(known) = core.known_summary(&summary.id) {
                    let updated = core.overlay(known);
                    core.publish(verre_proto::rpc::ServerEvent::ThreadsUpserted {
                        threads: vec![updated],
                    });
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                core.home
                    .log(&format!("Could not title {}: {error}", summary.id));
            }
        })
    }

    /// Names given in Verre before it kept the agent's title beside them yield to a later rename
    /// in the agent's own app once that title is recorded.
    pub(crate) fn record_title_bases(&self) {
        let pending: Vec<String> = self.home.read_state(|state| {
            state
                .threads
                .iter()
                .filter(|(_, overlay)| overlay.title.is_some() && overlay.title_base.is_none())
                .map(|(id, _)| id.clone())
                .collect()
        });
        let bases: Vec<(String, String)> = pending
            .into_iter()
            .filter_map(|id| {
                let title = self.store.get(&id).ok()??.title;
                Some((id, title))
            })
            .collect();
        if bases.is_empty() {
            return;
        }
        if let Err(error) = self.home.change_state(|state| {
            for (id, title) in bases {
                if let Some(overlay) = state.threads.get_mut(&id) {
                    overlay.title_base.get_or_insert(title);
                }
            }
        }) {
            self.home
                .log(&format!("Could not record session titles: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Mutex};

    use verre_agent_api::{
        async_trait, AgentError, AgentOptions, EventSink, Session, SessionPage, SessionRecord,
        StartRequest, Transcript,
    };
    use verre_proto::{
        rpc::{AuthenticateResult, ErrorCode, ServerEvent},
        AgentInfo, RawDirection, RawEntry, ThreadSource,
    };

    use super::*;
    use crate::{home::Home, registry::Registry};

    struct ManagedAgent {
        management: SessionManagement,
        calls: Mutex<Vec<String>>,
        refuse: bool,
        fail_first_suggest: Mutex<Option<ErrorCode>>,
    }

    struct StubSession;

    #[async_trait]
    impl Session for StubSession {
        fn native_id(&self) -> &str {
            "started"
        }
        async fn send(&self, _: Vec<verre_proto::ContentBlock>) -> Result<()> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<verre_proto::ConfigOption>> {
            Ok(Vec::new())
        }
        async fn respond(&self, _: &str, _: verre_proto::RequestResolution) -> Result<()> {
            Ok(())
        }
        async fn detach(&self) {}
        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(0))
        }
    }

    #[async_trait]
    impl Agent for ManagedAgent {
        fn id(&self) -> &str {
            "codex"
        }

        fn snapshot(&self) -> Option<AgentInfo> {
            let mut info = crate::registry::disabled_info("codex");
            info.installed = true;
            info.capabilities.session_management = self.management.clone();
            Some(info)
        }

        async fn info(&self) -> AgentInfo {
            self.snapshot().unwrap()
        }

        async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
            unreachable!()
        }

        async fn options(
            &self,
            _: Option<&Path>,
            _: &BTreeMap<String, String>,
        ) -> Result<AgentOptions> {
            Ok(AgentOptions::default())
        }

        async fn list(&self, _: Option<String>) -> Result<SessionPage> {
            Ok(SessionPage::default())
        }

        async fn read(&self, _: &str, _: Option<&Path>) -> Result<Transcript> {
            Ok(Transcript::default())
        }

        async fn start(&self, _: StartRequest, _: EventSink) -> Result<Arc<dyn Session>> {
            Ok(Arc::new(StubSession))
        }

        async fn attach(
            &self,
            _: &str,
            _: Option<&Path>,
            _: EventSink,
        ) -> Result<Arc<dyn Session>> {
            unreachable!()
        }

        async fn rename(&self, native_id: &str, _: Option<&Path>, title: &str) -> Result<()> {
            self.call(format!("rename {native_id} {title}"))
        }

        async fn set_archived(
            &self,
            native_id: &str,
            _: Option<&Path>,
            archived: bool,
        ) -> Result<()> {
            self.call(format!("archive {native_id} {archived}"))
        }

        async fn delete(&self, native_id: &str, _: Option<&Path>) -> Result<()> {
            self.call(format!("delete {native_id}"))
        }

        fn manages_attached_sessions(&self) -> bool {
            self.management.auto_title
        }
        async fn has_native_name(&self, _: &str) -> Result<bool> {
            let mut calls = self.calls.lock().unwrap();
            let named = self.refuse && calls.iter().any(|s| s.starts_with("sample:"));
            calls.push("read".into());
            Ok(named)
        }
        async fn suggest_title(&self, _: &str, prompt: &str) -> Result<String> {
            self.calls.lock().unwrap().push(format!("sample:{prompt}"));
            if let Some(code) = self.fail_first_suggest.lock().unwrap().take() {
                return Err(AgentError::new(code, "transient"));
            }
            Ok("Generated".into())
        }
        async fn shutdown(&self) {}
    }

    impl ManagedAgent {
        fn call(&self, call: String) -> Result<()> {
            self.calls.lock().unwrap().push(call);
            if self.refuse {
                return Err(AgentError::new(ErrorCode::AgentUnavailable, "refused"));
            }
            Ok(())
        }
    }

    fn setup(
        management: SessionManagement,
        refuse: bool,
    ) -> (tempfile::TempDir, Arc<Core>, Arc<ManagedAgent>) {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let agent = Arc::new(ManagedAgent {
            management,
            calls: Mutex::default(),
            refuse,
            fail_first_suggest: Mutex::new(None),
        });
        let core = Core::new(
            home,
            Registry::new([Arc::clone(&agent) as Arc<dyn Agent>]).unwrap(),
        );
        index(&core, "Native title");
        (root, core, agent)
    }

    fn index(core: &Core, title: &str) {
        let thread = crate::service::summary(
            "codex",
            SessionRecord {
                native_id: "native".into(),
                title: title.into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 1,
                source: ThreadSource::Cli,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        core.store.mark(&thread, None, title, title).unwrap();
    }

    fn rename(title: &str) -> ThreadUpdateParams {
        ThreadUpdateParams {
            thread_id: "codex:native".into(),
            title: Some(title.into()),
            archived: None,
            pinned: None,
        }
    }

    fn shown(core: &Core) -> String {
        core.overlay(core.store.get("codex:native").unwrap().unwrap())
            .title
    }

    #[tokio::test]
    async fn auto_title_checks_for_a_native_rename_after_sampling() {
        for renamed in [true, false] {
            let (_dir, core, agent) = setup(
                SessionManagement {
                    auto_title: true,
                    rename: true,
                    ..Default::default()
                },
                renamed,
            );
            core.home
                .update_settings(serde_json::json!({"autoTitle": true}), |_, _| Ok(()))
                .unwrap();
            let thread = core.thread("codex:native").await.unwrap();
            let mut events = core.events.subscribe();
            core.request_title_with_delay(
                thread.summary(),
                "Fix the login flow".into(),
                Duration::from_millis(1),
            )
            .await
            .unwrap();
            let calls = agent.calls.lock().unwrap();
            assert_eq!(calls[..3], ["read", "sample:Fix the login flow", "read"]);
            assert_eq!(
                calls.iter().any(|s| s == "rename native Generated"),
                !renamed
            );
            if !renamed {
                assert_eq!(shown(&core), "Generated");
                let upserted = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                    matches!(
                        &*event,
                        ServerEvent::ThreadsUpserted { threads }
                            if threads.iter().any(|t| t.id == "codex:native" && t.title == "Generated")
                    )
                });
                assert!(upserted);
            }
        }
    }

    #[tokio::test]
    async fn auto_title_retries_once_on_transient_failure_only() {
        let (_dir, core, agent) = setup(
            SessionManagement {
                auto_title: true,
                rename: true,
                ..Default::default()
            },
            false,
        );
        core.home
            .update_settings(serde_json::json!({"autoTitle": true}), |_, _| Ok(()))
            .unwrap();
        *agent.fail_first_suggest.lock().unwrap() = Some(ErrorCode::AgentUnavailable);
        let thread = core.thread("codex:native").await.unwrap();
        core.request_title_with_delay(
            thread.summary(),
            "Retry prompt".into(),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            [
                "read",
                "sample:Retry prompt",
                "sample:Retry prompt",
                "read",
                "rename native Generated"
            ]
        );
        assert_eq!(shown(&core), "Generated");

        let (_dir, core, agent) = setup(
            SessionManagement {
                auto_title: true,
                rename: true,
                ..Default::default()
            },
            false,
        );
        core.home
            .update_settings(serde_json::json!({"autoTitle": true}), |_, _| Ok(()))
            .unwrap();
        *agent.fail_first_suggest.lock().unwrap() = Some(ErrorCode::BadRequest);
        let thread = core.thread("codex:native").await.unwrap();
        core.request_title_with_delay(
            thread.summary(),
            "Bad prompt".into(),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(*agent.calls.lock().unwrap(), ["read", "sample:Bad prompt"]);
        assert_eq!(shown(&core), "Native title");
    }

    #[tokio::test]
    async fn start_triggers_auto_title_in_parallel_without_waiting_for_turn_end() {
        let (_dir, core, agent) = setup(
            SessionManagement {
                auto_title: true,
                rename: true,
                ..Default::default()
            },
            false,
        );
        core.home
            .update_settings(serde_json::json!({"autoTitle": true}), |_, _| Ok(()))
            .unwrap();
        let (summary, _thread) = core
            .start(
                verre_proto::rpc::ThreadStartParams {
                    agent_id: "codex".into(),
                    cwd: String::new(),
                    content: vec![verre_proto::ContentBlock::Text {
                        text: "Inspect auth timeout".into(),
                    }],
                    options: BTreeMap::new(),
                    client_message_id: None,
                    recover_only: None,
                },
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(summary.id, "codex:started");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if core
                .store
                .get("codex:started")
                .unwrap()
                .is_some_and(|thread| thread.title == "Generated")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected parallel auto-title to finish while turn is still running; calls={:?}",
                *agent.calls.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *agent.calls.lock().unwrap(),
            [
                "read",
                "sample:Inspect auth timeout",
                "read",
                "rename started Generated"
            ]
        );
    }

    #[tokio::test]
    async fn orphaned_internal_subagents_stay_hidden_from_root_listings() {
        let (_dir, core, _agent) = setup(
            SessionManagement {
                delete: true,
                ..Default::default()
            },
            false,
        );
        let sub = crate::service::summary(
            "antigravity",
            SessionRecord {
                native_id: "sub-1".into(),
                title: "Chunk 000-003 Transcriber".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 2,
                source: ThreadSource::Cli,
                origin: Some("antigravity-cli".into()),
                model: None,
                resumable: false,
                parent_native_id: Some("deleted-parent".into()),
                internal: true,
            },
        );
        core.store
            .mark(&sub, Some("antigravity:deleted-parent"), "m1", &sub.title)
            .unwrap();
        let default_roots = core
            .threads(verre_proto::rpc::ThreadsListParams::default())
            .unwrap();
        assert!(
            !default_roots
                .threads
                .iter()
                .any(|t| t.id == "antigravity:sub-1"),
            "orphaned internal subagent must not appear in default root list"
        );
        let with_internal = core
            .threads(verre_proto::rpc::ThreadsListParams {
                include_internal: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(with_internal
            .threads
            .iter()
            .any(|t| t.id == "antigravity:sub-1"));
    }

    fn archive(archived: bool) -> ThreadUpdateParams {
        ThreadUpdateParams {
            title: None,
            archived: Some(archived),
            ..rename("")
        }
    }

    #[tokio::test]
    async fn immediate_undo_reaches_the_agent_and_later_native_changes_win() {
        let (_dir, core, agent) = setup(
            SessionManagement {
                archive: true,
                ..Default::default()
            },
            false,
        );
        for archived in [true, false] {
            let result = core
                .update_thread_everywhere(archive(archived))
                .await
                .unwrap();
            assert_eq!(result.archived, archived);
            assert_eq!(
                core.store.get(&result.id).unwrap().unwrap().archived,
                archived
            );
        }
        assert_eq!(
            *agent.calls.lock().unwrap(),
            ["archive native true", "archive native false"]
        );
        let mut thread = core.store.get("codex:native").unwrap().unwrap();
        thread.archived = true;
        thread.updated_at += 5;
        core.store.mark(&thread, None, "external", "title").unwrap();
        assert!(
            core.overlay(core.store.get(&thread.id).unwrap().unwrap())
                .archived
        );
    }

    #[tokio::test]
    async fn a_refused_batch_item_stays_visible_and_out_of_undo() {
        let (dir, core, agent) = setup(
            SessionManagement {
                archive: true,
                ..Default::default()
            },
            true,
        );
        let mut thread = core.store.get("codex:native").unwrap().unwrap();
        let path = crate::files::normalize(dir.path())
            .to_string_lossy()
            .into_owned();
        thread.cwd = Some(path.clone());
        core.store.mark(&thread, None, "batch", "title").unwrap();
        let skipped = core
            .archive_project_threads_everywhere(ProjectArchiveParams {
                path: path.clone(),
                thread_ids: Some(["codex:unrelated".to_owned()].into()),
            })
            .await
            .unwrap();
        assert_eq!(skipped.archived_count, 0);
        assert!(agent.calls.lock().unwrap().is_empty());
        let result = core
            .archive_project_threads_everywhere(ProjectArchiveParams {
                path,
                thread_ids: None,
            })
            .await
            .unwrap();
        assert_eq!(*agent.calls.lock().unwrap(), ["archive native true"]);
        assert_eq!(result.archived_count, 0);
        assert!(result.archived_thread_ids.is_empty());
        assert!(result.failures.contains_key(&thread.id));
        assert!(!core.overlay(thread).archived);
    }

    #[tokio::test]
    async fn a_new_name_goes_to_an_agent_that_keeps_names_and_a_later_native_one_wins() {
        let management = SessionManagement {
            rename: true,
            archive: true,
            ..SessionManagement::default()
        };
        let (_root, core, agent) = setup(management, false);
        let thread = core
            .update_thread_everywhere(rename(" Mine "))
            .await
            .unwrap();
        assert_eq!(thread.title, "Mine");
        assert_eq!(
            core.store.get("codex:native").unwrap().unwrap().title,
            "Mine"
        );
        assert!(core.home.read_state(|state| state
            .threads
            .get("codex:native")
            .and_then(|o| o.title.as_ref())
            .is_none()));
        let second = core
            .update_thread_everywhere(rename("Final"))
            .await
            .unwrap();
        assert_eq!(second.title, "Final");
        assert_eq!(shown(&core), "Final");
        core.update_thread_everywhere(ThreadUpdateParams {
            title: None,
            archived: Some(true),
            ..rename("")
        })
        .await
        .unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            [
                "rename native Mine",
                "rename native Final",
                "archive native true"
            ]
        );
        index(&core, "Final");
        assert_eq!(shown(&core), "Final");
        index(&core, "Renamed in the agent's app");
        assert_eq!(shown(&core), "Renamed in the agent's app");
    }

    #[tokio::test]
    async fn names_stay_in_verre_for_agents_without_names_and_clear_back_to_theirs() {
        let (_root, core, agent) = setup(SessionManagement::default(), false);
        core.update_thread_everywhere(rename("Mine")).await.unwrap();
        assert!(agent.calls.lock().unwrap().is_empty());
        assert_eq!(shown(&core), "Mine");
        core.update_thread_everywhere(rename("  ")).await.unwrap();
        assert_eq!(shown(&core), "Native title");
    }

    #[tokio::test]
    async fn a_refused_rename_changes_nothing() {
        let management = SessionManagement {
            rename: true,
            ..SessionManagement::default()
        };
        let (_root, core, _agent) = setup(management, true);
        assert!(core.update_thread_everywhere(rename("Mine")).await.is_err());
        assert_eq!(shown(&core), "Native title");
    }

    #[tokio::test]
    async fn names_from_before_title_bases_yield_once_the_agent_renames() {
        let (_root, core, _agent) = setup(SessionManagement::default(), false);
        core.home
            .change_state(|state| {
                state
                    .threads
                    .entry("codex:native".into())
                    .or_default()
                    .title = Some("Old".into());
            })
            .unwrap();
        index(&core, "Renamed elsewhere");
        assert_eq!(shown(&core), "Old");
        core.record_title_bases();
        assert_eq!(shown(&core), "Old");
        index(&core, "Renamed again");
        assert_eq!(shown(&core), "Renamed again");
    }

    #[tokio::test]
    async fn deleting_goes_through_the_agent_and_takes_verres_records_with_it() {
        let management = SessionManagement {
            delete: true,
            ..SessionManagement::default()
        };
        let (_root, core, agent) = setup(management.clone(), false);
        core.home
            .change_state(|state| {
                state
                    .threads
                    .entry("codex:native".into())
                    .or_default()
                    .pinned = Some(true);
            })
            .unwrap();
        let wire = RawEntry {
            ts: 0,
            direction: RawDirection::Sent,
            text: "{}".into(),
        };
        core.home.write_raw("codex:native", &[wire]).unwrap();
        let child = crate::service::summary(
            "codex",
            SessionRecord {
                native_id: "review".into(),
                title: "Review".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 2,
                source: ThreadSource::Cli,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: Some("native".into()),
                internal: true,
            },
        );
        core.store
            .mark(&child, Some("codex:native"), "review", "Review")
            .unwrap();
        assert_eq!(
            core.delete_children("codex:native").unwrap(),
            ["codex:review"]
        );
        assert!(core.delete_thread("codex:native", &[]).await.is_err());
        assert!(agent.calls.lock().unwrap().is_empty());
        let mut events = core.events.subscribe();
        core.delete_thread("codex:native", &["codex:review".into()])
            .await
            .unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            ["delete review", "delete native"]
        );
        assert!(core.store.get("codex:native").unwrap().is_none());
        assert!(core.store.get("codex:review").unwrap().is_none());
        assert!(core.home.read_state(|state| state.threads.is_empty()));
        assert!(core.home.read_raw("codex:native").unwrap().is_empty());
        let removed: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match &*event {
                ServerEvent::ThreadsRemoved { thread_ids } => Some(thread_ids.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(removed, ["codex:review", "codex:native"]);

        let (_root, core, agent) = setup(management.clone(), true);
        core.store
            .mark(&child, Some("codex:native"), "review", "Review")
            .unwrap();
        assert!(core
            .delete_thread("codex:native", std::slice::from_ref(&child.id))
            .await
            .is_err());
        assert_eq!(*agent.calls.lock().unwrap(), ["delete review"]);
        assert!(core.store.get(&child.id).unwrap().is_some());
        assert!(core.store.get("codex:native").unwrap().is_some());
        let (_root, core, agent) = setup(management, true);
        assert!(core.delete_thread("codex:native", &[]).await.is_err());
        assert_eq!(*agent.calls.lock().unwrap(), ["delete native"]);
        assert!(core.store.get("codex:native").unwrap().is_some());
    }
}
