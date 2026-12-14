//! Renaming, archiving and deleting sessions through each agent's own interface. What an agent
//! keeps no record of stays in Verre's overlay, and clients say so from
//! `AgentCapabilities.sessionManagement`.

use std::{path::Path, sync::Arc};

use verre_agent_api::{Agent, Result};
use verre_proto::{
    rpc::{ProjectAddParams, ProjectArchiveResult, ThreadUpdateParams},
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
        let title = params
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty());
        if title.is_some() || params.archived.is_some() {
            let summary = self.known_summary(&params.thread_id)?;
            let registry = self.registry();
            if let Ok(agent) = registry.get(&summary.agent_id) {
                let manage = Self::management(agent.as_ref());
                let rename = title.filter(|_| manage.rename);
                let archive = params
                    .archived
                    .filter(|archived| manage.archive && *archived != summary.archived);
                if rename.is_some() || archive.is_some() {
                    self.check_agent_enabled(&summary.agent_id)?;
                    if !agent.manages_attached_sessions() {
                        self.release_for_change(&summary.id).await?;
                    }
                    let cwd = summary.cwd.as_deref().map(Path::new);
                    if let Some(title) = rename {
                        self.user_agent_call_on(&registry, &summary.agent_id, || {
                            agent.rename(&summary.native_id, cwd, title)
                        })
                        .await?;
                    }
                    if let Some(archived) = archive {
                        self.user_agent_call_on(&registry, &summary.agent_id, || {
                            agent.set_archived(&summary.native_id, cwd, archived)
                        })
                        .await?;
                    }
                }
            }
        }
        self.update_thread(params)
    }

    /// `projects.archiveThreads`, then the same in the agents' own records where they keep it.
    pub(crate) async fn archive_project_threads_everywhere(
        self: &Arc<Self>,
        params: ProjectAddParams,
    ) -> Result<ProjectArchiveResult> {
        let core = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || core.archive_project_threads(params))
            .await
            .map_err(internal)??;
        let registry = self.registry();
        for id in &result.archived_thread_ids {
            let Ok(summary) = self.known_summary(id) else {
                continue;
            };
            let Ok(agent) = registry.get(&summary.agent_id) else {
                continue;
            };
            if !Self::management(agent.as_ref()).archive || summary.archived {
                continue;
            }
            let cwd = summary.cwd.as_deref().map(Path::new);
            if let Err(error) = self
                .user_agent_call_on(&registry, &summary.agent_id, || {
                    agent.set_archived(&summary.native_id, cwd, true)
                })
                .await
            {
                self.home.log(&format!(
                    "Archived {id} in Verre, but its agent did not: {error}"
                ));
            }
        }
        Ok(result)
    }

    /// `threads.delete`: removes the session from the agent's own records through the agent's
    /// own interface, then everything Verre kept about it.
    pub(crate) async fn delete_thread(self: &Arc<Self>, thread_id: &str) -> Result<()> {
        let summary = self.known_summary(thread_id)?;
        self.check_agent_enabled(&summary.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&summary.agent_id)?;
        self.release_for_change(thread_id).await?;
        let cwd = summary.cwd.as_deref().map(Path::new);
        self.user_agent_call_on(&registry, &summary.agent_id, || {
            agent.delete(&summary.native_id, cwd)
        })
        .await?;
        let mut gone = vec![thread_id.to_owned()];
        // Sub-agent sessions the agent ran for this conversation, such as a Codex review, are
        // part of it; the agent's own delete keeps them, and nothing else would show them again.
        for (child, link) in self.store.children(thread_id).unwrap_or_default() {
            let Ok(Some(native)) = self.store.get(&child) else {
                continue;
            };
            if native.agent_id != summary.agent_id
                || !native.internal
                || link.confidence != verre_proto::LinkConfidence::Exact
            {
                continue;
            }
            let cwd = native.cwd.as_deref().map(Path::new);
            match self
                .user_agent_call_on(&registry, &summary.agent_id, || {
                    agent.delete(&native.native_id, cwd)
                })
                .await
            {
                Ok(()) => gone.push(child),
                Err(error) => self.home.log(&format!(
                    "Could not delete {child} with its parent: {error}"
                )),
            }
        }
        for id in &gone {
            self.sessions.remove(id);
        }
        let mut changes = self.store.remove(gone.clone())?;
        for id in gone {
            if !changes.removed.contains(&id) {
                changes.removed.push(id);
            }
        }
        self.publish_history(changes);
        Ok(())
    }

    /// After the first turn of a session started in Verre, asks its agent for a short title in a
    /// side request and saves it as the session's own name, unless the user named it meanwhile.
    pub(crate) fn request_title(self: &Arc<Self>, summary: ThreadSummary) {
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
                if !agent.manages_attached_sessions() || named(&core) {
                    return Ok(());
                }
                let title = core
                    .user_agent_call_on(&registry, &summary.agent_id, || {
                        agent.suggest_title(&summary.native_id)
                    })
                    .await?;
                if named(&core) {
                    return Ok(());
                }
                let cwd = summary.cwd.as_deref().map(Path::new);
                core.user_agent_call_on(&registry, &summary.agent_id, || {
                    agent.rename(&summary.native_id, cwd, &title)
                })
                .await
            }
            .await;
            if let Err(error) = result {
                core.home
                    .log(&format!("Could not title {}: {error}", summary.id));
            }
        });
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
            unreachable!()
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
        core.update_thread_everywhere(ThreadUpdateParams {
            title: None,
            archived: Some(true),
            ..rename("")
        })
        .await
        .unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            ["rename native Mine", "archive native true"]
        );
        index(&core, "Mine");
        assert_eq!(shown(&core), "Mine");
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
        assert_eq!(core.store.children("codex:native").unwrap().len(), 1);
        let mut events = core.events.subscribe();
        core.delete_thread("codex:native").await.unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            ["delete native", "delete review"]
        );
        assert!(core.store.get("codex:native").unwrap().is_none());
        assert!(core.store.get("codex:review").unwrap().is_none());
        assert!(core.home.read_state(|state| state.threads.is_empty()));
        assert!(core.home.read_raw("codex:native").unwrap().is_empty());
        let removed = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(&*event, ServerEvent::ThreadsRemoved { thread_ids } if thread_ids.contains(&"codex:native".to_owned()) && thread_ids.contains(&"codex:review".to_owned()))
        });
        assert!(removed);

        let (_root, core, _agent) = setup(management, true);
        assert!(core.delete_thread("codex:native").await.is_err());
        assert!(core.store.get("codex:native").unwrap().is_some());
    }
}
