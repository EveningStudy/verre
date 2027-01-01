//! Which rows the sidebar lists, ported from `apps/web/src/components/sidebar/Sidebar.tsx` and
//! `apps/web/src/lib/quickChats.ts`.

use std::collections::{HashMap, HashSet};

use verre_proto::{rpc::AppInfo, Project, ThreadSource, ThreadStatus, ThreadSummary};

use crate::{
    format::{basename, path_key, project_places, tilde_path},
    prefs::{SidebarOrder, SidebarScope},
    store::{compare_active, is_active_root, Store},
    thread_state::{self, Attention},
};

/// Threads listed per project before "Show more".
pub const PAGE: usize = 5;
pub const QUICK_KEY: &str = "\u{0}quick";
pub const ARCHIVED_KEY: &str = "\u{0}archived";
const DAY: i64 = 86_400_000;

fn components(path: &str) -> Vec<String> {
    path.split(['\\', '/']).map(str::to_lowercase).collect()
}

fn is_date(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// Folders an agent's desktop app or Verre creates for one-off chats.
fn quick_chat_layout(path: &str) -> bool {
    let parts = components(path);
    let at = |index: usize| parts.get(index).map(String::as_str).unwrap_or_default();
    (0..parts.len()).any(|index| {
        let part = at(index);
        (part == "documents" && at(index + 1) == "codex" && is_date(at(index + 2)))
            || (part == ".codex" && at(index + 1) == "worktrees" && index + 2 < parts.len())
            || (matches!(part, ".verre" | ".vetro") && at(index + 1) == "scratch")
            || ((part == "claude" || part.starts_with("claude-") || part.starts_with("claude "))
                && index + 2 < parts.len()
                && (at(index + 1) == "scratch-workspaces"
                    || (at(index + 2) == "scratch-workspaces" && index + 3 < parts.len())))
    })
}

fn clean(value: &str) -> String {
    value
        .strip_prefix("\\\\?\\")
        .unwrap_or(value)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn quick_chat_path(path: &str, app: Option<&AppInfo>) -> bool {
    if path.trim().is_empty() || quick_chat_layout(path) {
        return true;
    }
    let Some(app) = app else { return false };
    if path_key(path) == path_key(&app.home_dir) {
        return true;
    }
    let target = clean(path);
    app.quick_chat_dirs.iter().any(|dir| {
        let root = clean(dir);
        target == root || target.starts_with(&format!("{root}/"))
    })
}

/// Listed flat under Quick chats unless the user pinned, hid or added the folder.
pub fn is_quick_chat_folder(path: &str, projects: &[Project], app: Option<&AppInfo>) -> bool {
    if !quick_chat_path(path, app) {
        return false;
    }
    let key = path_key(path);
    !projects.iter().any(|project| {
        (project.pinned || project.hidden || project.added) && path_key(&project.path) == key
    })
}

/// Throwaway checkouts and temp folders: out of the main list unless something happens there.
pub fn is_scratch_or_temp(path: &str) -> bool {
    let path = clean(path);
    let base = path.rsplit('/').next().unwrap_or_default();
    if base.starts_with("tmp.") || base.starts_with("scratch-") || base.starts_with("temp-") {
        return true;
    }
    path.split('/')
        .any(|part| matches!(part, ".orchestra" | ".verre" | ".vetro" | "temp"))
        || path == "/tmp"
        || path.starts_with("/tmp/")
        || path.starts_with("/private/tmp/")
        || path == "/private/tmp"
        || path.starts_with("/var/folders/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heading {
    Active,
    Pinned,
    Quick,
    Projects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Older,
    Missing,
    Archived,
}

impl Group {
    pub fn key(self) -> &'static str {
        match self {
            Group::Older => "older",
            Group::Missing => "missing",
            Group::Archived => "archived",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    Input,
    Error,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    Loading,
    NoChildren,
    NoMatches,
    NoProjects,
    NoThreads,
    Missing,
}

/// Why the projects list is empty, offered with the way to see them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    /// Projects the user hid.
    Hidden,
    /// Chats of turned-off agents.
    Disabled,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Heading {
        heading: Heading,
        count: usize,
    },
    Project {
        path: String,
        /// `None` for the "Other" group, which has no folder.
        name: Option<String>,
        suffix: Option<String>,
        exists: bool,
        pinned: bool,
        hidden: bool,
        count: usize,
        archivable: usize,
        /// Every chat is loaded and none can be archived.
        nothing_to_archive: bool,
        collapsed: bool,
        attention: Option<Dot>,
    },
    Thread {
        id: String,
        in_project: bool,
        /// Project named beside the title.
        context: Option<String>,
        /// Branch of the worktree the thread runs in.
        branch: Option<String>,
        children_open: bool,
        /// Set for a linked child listed under its parent.
        parent: Option<String>,
        /// Place in the Active group, which the row keeps while its thread is open.
        slot: Option<usize>,
        /// Listed under Active too, where it is highlighted.
        echo: bool,
        in_pinned: bool,
    },
    More {
        path: String,
        hidden: usize,
        remote: usize,
        expanded: bool,
        flat: bool,
    },
    Section {
        group: Group,
        count: usize,
        open: bool,
    },
    Automated {
        group: String,
        count: usize,
        open: bool,
    },
    Note {
        note: Note,
        in_project: bool,
        nested: bool,
    },
    Hint(Hint),
    LoadAll,
}

/// What the sidebar itself keeps: expanded "show more" lists and open child lists.
#[derive(Debug, Clone, Default)]
pub struct ViewState {
    pub expanded_more: HashSet<String>,
    pub children_open: HashSet<String>,
    pub children_loading: HashSet<String>,
    /// The thread last opened from the Active group, and its place there.
    pub held: Option<(String, usize)>,
    /// Rows stay where they are while the user aims at one, whatever the agents do meanwhile.
    pub frozen: Option<Frozen>,
}

/// The Active group and the order of everything as they were when the pointer began to move.
#[derive(Debug, Clone)]
pub struct Frozen {
    active: Vec<String>,
    at: HashMap<String, i64>,
}

impl Frozen {
    pub fn new(store: &Store, rows: &[Row]) -> Self {
        Self {
            active: rows
                .iter()
                .filter_map(|row| match row {
                    Row::Thread { id, slot, .. } => slot.map(|_| id.clone()),
                    _ => None,
                })
                .collect(),
            at: store
                .threads
                .values()
                .map(|thread| (thread.id.clone(), thread.updated_at))
                .collect(),
        }
    }
}

impl ViewState {
    /// Lets the held row go once another thread is open.
    pub fn follow(&mut self, active: Option<&str>) {
        self.held.take_if(|(id, _)| active != Some(id.as_str()));
    }
}

struct Entry<'a> {
    project: &'a Project,
    key: String,
    list: Vec<&'a ThreadSummary>,
    latest: i64,
    manual: bool,
    sticky: bool,
    contains_active: bool,
}

struct Builder<'a> {
    store: &'a Store,
    view: &'a ViewState,
    rows: Vec<Row>,
    active: Option<&'a str>,
    /// Folder key of a worktree to its main project's key and branch label.
    worktree_parent: HashMap<String, (String, String)>,
    loaded: HashMap<String, Loaded>,
    children: HashMap<&'a str, Vec<&'a ThreadSummary>>,
    /// Threads listed under Active.
    attention: HashSet<&'a str>,
}

impl<'a> Builder<'a> {
    fn open_group(&self, key: &str, default: bool) -> bool {
        self.store
            .ui
            .sidebar_groups_open
            .get(key)
            .copied()
            .unwrap_or(default)
    }

    fn thread(&mut self, thread: &ThreadSummary, in_project: bool, context: Option<String>) {
        self.listed_thread(thread, in_project, context, None, false);
    }

    fn worktree(&self, thread: &ThreadSummary) -> Option<&(String, String)> {
        self.worktree_parent
            .get(&path_key(thread.cwd.as_deref().unwrap_or_default()))
    }

    fn listed_thread(
        &mut self,
        thread: &ThreadSummary,
        in_project: bool,
        context: Option<String>,
        slot: Option<usize>,
        in_pinned: bool,
    ) {
        let open = thread.child_count > 0 && self.view.children_open.contains(&thread.id);
        self.rows.push(Row::Thread {
            id: thread.id.clone(),
            in_project,
            context,
            branch: self.worktree(thread).map(|(_, branch)| branch.clone()),
            children_open: open,
            parent: None,
            slot,
            // A thread already listed as Active is highlighted there only.
            echo: slot.is_none() && self.attention.contains(thread.id.as_str()),
            in_pinned,
        });
        if !open {
            return;
        }
        match self.children.get(thread.id.as_str()) {
            Some(children) => {
                for child in children {
                    self.rows.push(Row::Thread {
                        id: child.id.clone(),
                        in_project,
                        context: None,
                        branch: None,
                        children_open: false,
                        parent: Some(thread.id.clone()),
                        slot: None,
                        echo: false,
                        in_pinned: false,
                    });
                }
            }
            None => self.rows.push(Row::Note {
                note: if self.view.children_loading.contains(&thread.id) {
                    Note::Loading
                } else {
                    Note::NoChildren
                },
                in_project,
                nested: true,
            }),
        }
    }

    /// The project each listed thread belongs to, when they come from more than one: naming the
    /// same project on every row would only squeeze the titles. A quick chat has none.
    fn folder_labels(&self, threads: &[&ThreadSummary]) -> Vec<Option<String>> {
        let labels: Vec<_> = threads
            .iter()
            .map(|thread| self.folder_label(thread))
            .collect();
        if labels.windows(2).all(|pair| pair[0] == pair[1]) {
            return vec![None; labels.len()];
        }
        labels
            .into_iter()
            .map(|label| label.map(|(_, name)| name))
            .collect()
    }

    /// The folder key and name of a thread's project.
    fn folder_label(&self, thread: &ThreadSummary) -> Option<(String, String)> {
        let cwd = thread.cwd.as_deref().unwrap_or_default();
        let projects = &self.store.projects;
        if is_quick_chat_folder(cwd, projects, self.store.app.as_ref()) {
            return None;
        }
        let main = self.worktree(thread).and_then(|(main, _)| {
            projects
                .iter()
                .find(|project| path_key(&project.path) == *main)
        });
        let folder = main.map_or(cwd, |project| &project.path);
        Some(basename(folder))
            .filter(|name| !name.is_empty())
            .map(|name| (path_key(folder), name.to_owned()))
    }
}

/// One key per row for element ids, stable while the row stays where it is. A thread can be
/// listed twice (under Active or Pinned and again in its project), so a key names its section.
pub fn row_keys(rows: &[Row]) -> Vec<String> {
    let mut section = String::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    rows.iter()
        .map(|row| {
            let own = match row {
                Row::Heading { heading, .. } => {
                    section = format!("{heading:?}");
                    "heading".to_owned()
                }
                Row::Project { path, .. } => {
                    section = format!("project {path}");
                    "project".to_owned()
                }
                Row::Section { group, .. } => {
                    section = group.key().to_owned();
                    "section".to_owned()
                }
                Row::Thread { id, parent, .. } => {
                    format!("thread {id} {}", parent.as_deref().unwrap_or_default())
                }
                Row::More { path, .. } => format!("more {path}"),
                Row::Automated { group, .. } => format!("automated {group}"),
                Row::Note { note, nested, .. } => format!("note {note:?} {nested}"),
                Row::Hint(hint) => format!("hint {hint:?}"),
                Row::LoadAll => "load all".to_owned(),
            };
            let key = format!("{section}/{own}");
            let repeat = seen.entry(key.clone()).or_default();
            *repeat += 1;
            match *repeat {
                1 => key,
                n => format!("{key}#{n}"),
            }
        })
        .collect()
}

/// Listed sessions of one folder already here, to set against the totals the host reports.
#[derive(Debug, Clone, Copy, Default)]
struct Loaded {
    own: usize,
    automated: usize,
}

/// The rows of the sidebar, in order. `now` decides which folders count as older.
pub fn rows(store: &Store, view: &ViewState, now: i64) -> Vec<Row> {
    let filters = &store.filters;
    let scope = store.ui.sidebar_scope;
    let scoped = scope == SidebarScope::Verre;
    let filtering = !filters.agent_ids.is_empty() || !filters.sources.is_empty();
    let projects = &store.projects;
    let app = store.app.as_ref();
    let active = store.route.thread();

    let at = |thread: &ThreadSummary| {
        view.frozen
            .as_ref()
            .and_then(|frozen| frozen.at.get(&thread.id).copied())
            .unwrap_or(thread.updated_at)
    };
    let recent =
        |a: &&ThreadSummary, b: &&ThreadSummary| at(b).cmp(&at(a)).then_with(|| a.id.cmp(&b.id));
    let by_pin_then_recent =
        |a: &&ThreadSummary, b: &&ThreadSummary| b.pinned.cmp(&a.pinned).then_with(|| recent(a, b));

    let mut all: Vec<&ThreadSummary> = store
        .threads
        .values()
        .filter(|thread| thread.parent.is_none())
        .collect();
    all.sort_by(recent);

    // The open thread shows whatever the filters say, so a thread just started is never missing.
    let base_matches = |thread: &ThreadSummary| {
        (Some(thread.id.as_str()) == active
            || (scope == SidebarScope::All || thread.source == ThreadSource::Verre)
                && (filters.agent_ids.is_empty() || filters.agent_ids.contains(&thread.agent_id))
                && (filters.sources.is_empty() || filters.sources.contains(&thread.source)))
            && (!thread.internal
                || filters.show_internal
                || filters.sources.contains(&ThreadSource::Exec))
            && (!thread_state::is_catalog_stub(thread) || filters.show_internal)
            && !store.agent_disabled(&thread.agent_id)
    };
    let matches = |thread: &ThreadSummary| {
        base_matches(thread) && (filters.show_archived || !thread.archived)
    };

    let known: HashMap<String, &Project> = projects
        .iter()
        .map(|project| (path_key(&project.path), project))
        .collect();
    let mut worktree_parent: HashMap<String, (String, String)> = HashMap::new();
    let mut worktree_paths: Vec<&String> = store.worktrees.keys().collect();
    worktree_paths.sort();
    for cwd in worktree_paths {
        let info = &store.worktrees[cwd];
        let Some(main_root) = info.main_root.as_deref().filter(|_| info.is_repo) else {
            continue;
        };
        let main_key = path_key(main_root);
        let Some(main) = known.get(&main_key) else {
            continue;
        };
        let joins = |key: &str| {
            let project = known.get(key);
            !project.is_some_and(|p| p.pinned) && project.is_some_and(|p| p.hidden) == main.hidden
        };
        for worktree in &info.worktrees {
            let key = path_key(&worktree.path);
            if key == main_key || !joins(&key) {
                continue;
            }
            let label = worktree
                .branch
                .clone()
                .unwrap_or_else(|| basename(&worktree.path).to_owned());
            worktree_parent.insert(key, (main_key.clone(), label));
        }
        let own = path_key(cwd);
        if own != main_key && !worktree_parent.contains_key(&own) && joins(&own) {
            let label = info
                .worktrees
                .iter()
                .find(|worktree| path_key(&worktree.path) == own)
                .and_then(|worktree| worktree.branch.clone())
                .unwrap_or_else(|| basename(cwd).to_owned());
            worktree_parent.insert(own, (main_key.clone(), label));
        }
    }
    // Git forgets a removed worktree; its sessions stay with the repository they were part of.
    let own_roots: HashSet<String> = store
        .worktrees
        .values()
        .filter_map(|info| info.main_root.as_deref().map(path_key))
        .collect();
    for project in projects {
        let key = path_key(&project.path);
        let Some(main_root) = project.worktree_of.as_deref().map(path_key) else {
            continue;
        };
        let joins = known
            .get(&main_root)
            .is_some_and(|main| !project.pinned && project.hidden == main.hidden);
        if !joins
            || main_root == key
            || worktree_parent.contains_key(&key)
            || own_roots.contains(&key)
        {
            continue;
        }
        let label = project
            .branch
            .clone()
            .unwrap_or_else(|| basename(&project.path).to_owned());
        worktree_parent.insert(key, (main_root, label));
    }
    let main_key = |thread: &ThreadSummary| {
        let key = path_key(thread.cwd.as_deref().unwrap_or_default());
        worktree_parent
            .get(&key)
            .map_or(key.clone(), |(main, _)| main.clone())
    };

    let mut loaded: HashMap<String, Loaded> = HashMap::new();
    let mut by_project: HashMap<String, Vec<&ThreadSummary>> = HashMap::new();
    let mut project_order: Vec<String> = Vec::new();
    for thread in &all {
        let raw = path_key(thread.cwd.as_deref().unwrap_or_default());
        let count = loaded.entry(raw).or_default();
        if thread.internal || thread_state::is_catalog_stub(thread) {
            count.automated += 1;
        } else {
            count.own += 1;
        }
        if !matches(thread) {
            continue;
        }
        let key = main_key(thread);
        let list = by_project.entry(key.clone()).or_default();
        if list.is_empty() {
            project_order.push(key);
        }
        list.push(thread);
    }
    for list in by_project.values_mut() {
        list.sort_by(by_pin_then_recent);
    }

    let hidden_paths = store.hidden_project_keys();
    let quick_key = |key: &str| is_quick_chat_folder(key, projects, app);
    let visible_path = |key: &str| filters.show_hidden || !hidden_paths.contains(key);

    let mut attention: Vec<&ThreadSummary> = match &view.frozen {
        Some(frozen) => frozen
            .active
            .iter()
            .filter_map(|id| store.threads.get(id))
            .filter(|thread| filters.show_archived || !thread.archived)
            .collect(),
        None => {
            let mut active: Vec<_> = all
                .iter()
                .copied()
                .filter(|thread| is_active_root(thread, filters, &store.unread))
                .collect();
            active.sort_by(|a, b| compare_active(a, b));
            active
        }
    };
    // The row the reader just opened keeps its place although opening it cleared what put it
    // there, so the next row does not jump under the pointer.
    if let Some((id, slot)) = &view.held {
        let held = store.threads.get(id).filter(|thread| !thread.archived);
        if let Some(thread) = held.filter(|_| active == Some(id.as_str())) {
            if !attention.iter().any(|listed| listed.id == *id) {
                attention.insert((*slot).min(attention.len()), thread);
            }
        }
    }
    let attention_ids: HashSet<&str> = attention.iter().map(|t| t.id.as_str()).collect();
    let pinned: Vec<&ThreadSummary> = all
        .iter()
        .copied()
        .filter(|thread| {
            thread.pinned
                && !thread.archived
                && !attention_ids.contains(thread.id.as_str())
                && matches(thread)
                && visible_path(&main_key(thread))
        })
        .collect();
    let archived: Vec<&ThreadSummary> = if filters.show_archived {
        Vec::new()
    } else {
        all.iter()
            .copied()
            .filter(|thread| {
                thread.archived && base_matches(thread) && visible_path(&main_key(thread))
            })
            .collect()
    };

    let mut quick: Vec<&ThreadSummary> = project_order
        .iter()
        .filter(|key| quick_key(key) && visible_path(key))
        .flat_map(|key| by_project[key].iter().copied())
        .collect();
    quick.sort_by(by_pin_then_recent);

    let shown: Vec<&Project> = projects
        .iter()
        .filter(|project| {
            let key = path_key(&project.path);
            (filters.show_hidden || !project.hidden)
                && !worktree_parent.contains_key(&key)
                && !quick_key(&key)
                && (scope == SidebarScope::All
                    || project.pinned
                    || project.thread_count == 0
                    || by_project.contains_key(&key))
        })
        .collect();
    let mut other: Vec<&ThreadSummary> = project_order
        .iter()
        .filter(|key| {
            !known.contains_key(*key) && !worktree_parent.contains_key(*key) && !quick_key(key)
        })
        .flat_map(|key| by_project[key].iter().copied())
        .collect();
    other.sort_by(by_pin_then_recent);

    let suffixes = project_places(&store.projects);

    let turned_off: HashSet<String> = all
        .iter()
        .filter(|thread| store.agent_disabled(&thread.agent_id))
        .map(|thread| path_key(thread.cwd.as_deref().unwrap_or_default()))
        .collect();
    let active_thread = active.and_then(|id| {
        store
            .threads
            .get(id)
            .or_else(|| store.open.get(id).map(|o| &o.summary))
    });
    let active_key = active_thread.map(main_key).filter(|key| !key.is_empty());
    let activity_days = i64::from(store.ui.sidebar_activity_days);
    let cutoff = (activity_days != 0).then(|| now / 60_000 * 60_000 - activity_days * DAY);

    let (mut workspaces, mut older, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for project in shown {
        let key = path_key(&project.path);
        let list = by_project.get(&key).cloned().unwrap_or_default();
        let newest = list.iter().map(|t| at(t)).max();
        let latest = newest.or(if project.thread_count == 0 {
            project.last_activity_at
        } else {
            project.last_root_activity_at
        });
        let busy = list
            .iter()
            .any(|t| thread_state::needs_attention(t) || store.unread.contains_key(&t.id));
        let contains_active = active_key.as_deref() == Some(key.as_str())
            || list.iter().any(|t| Some(t.id.as_str()) == active);
        // "No threads" would not be true of a project whose agents are turned off.
        let emptied = project.added && list.is_empty() && !turned_off.contains(&key);
        let manual = project.pinned || ((emptied || project.thread_count == 0) && !scoped);
        let entry = Entry {
            project,
            key,
            latest: latest.unwrap_or(0),
            manual,
            sticky: project.pinned || busy || contains_active,
            contains_active,
            list,
        };
        if entry.sticky {
            workspaces.push(entry);
        } else if !project.exists || is_scratch_or_temp(&project.path) {
            if !entry.list.is_empty() {
                missing.push(entry);
            }
        } else if (!entry.list.is_empty() || manual)
            && (emptied || cutoff.is_none_or(|cutoff| latest.is_none_or(|latest| latest >= cutoff)))
        {
            workspaces.push(entry);
        } else {
            older.push(entry);
        }
    }
    workspaces.sort_by(|a, b| {
        b.project
            .pinned
            .cmp(&a.project.pinned)
            .then_with(|| b.latest.cmp(&a.latest))
    });
    older.sort_by_key(|entry| std::cmp::Reverse(entry.latest));
    missing.sort_by_key(|entry| std::cmp::Reverse(entry.latest));

    let mut children: HashMap<&str, Vec<&ThreadSummary>> = HashMap::new();
    for thread in store.threads.values() {
        if let Some(parent) = &thread.parent {
            if view.children_open.contains(&parent.thread_id) {
                children
                    .entry(parent.thread_id.as_str())
                    .or_default()
                    .push(thread);
            }
        }
    }
    for list in children.values_mut() {
        list.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
    }

    let mut builder = Builder {
        store,
        view,
        rows: Vec::new(),
        active,
        worktree_parent,
        loaded,
        children,
        attention: attention_ids,
    };

    for (heading, list) in [(Heading::Active, &attention), (Heading::Pinned, &pinned)] {
        if list.is_empty() {
            continue;
        }
        builder.rows.push(Row::Heading {
            heading,
            count: list.len(),
        });
        let contexts = builder.folder_labels(list);
        for (at, (thread, context)) in list.iter().zip(contexts).enumerate() {
            let slot = (heading == Heading::Active).then_some(at);
            builder.listed_thread(thread, false, context, slot, heading == Heading::Pinned);
        }
    }

    let quick_section = |builder: &mut Builder| {
        if quick.is_empty() {
            return;
        }
        builder.rows.push(Row::Heading {
            heading: Heading::Quick,
            count: quick.len(),
        });
        let expanded = builder.view.expanded_more.contains(QUICK_KEY);
        let active_at = quick
            .iter()
            .position(|t| Some(t.id.as_str()) == builder.active);
        let limit = if expanded {
            quick.len()
        } else {
            PAGE.max(active_at.map_or(0, |at| at + 1))
        };
        for thread in quick.iter().take(limit) {
            builder.thread(thread, false, None);
        }
        let hidden = quick.len().saturating_sub(limit);
        if hidden > 0 || expanded {
            builder.rows.push(Row::More {
                path: QUICK_KEY.into(),
                hidden,
                remote: 0,
                expanded,
                flat: true,
            });
        }
    };

    let projects_section = |builder: &mut Builder| {
        builder.rows.push(Row::Heading {
            heading: Heading::Projects,
            count: 0,
        });
        let start = builder.rows.len();
        let remote_for = |builder: &Builder, entry: &Entry| -> usize {
            if filtering
                || scoped
                || entry.key.is_empty()
                || builder.store.project_cursors.get(&entry.project.path) == Some(&None)
            {
                return 0;
            }
            let loaded = builder.loaded.get(&entry.key).copied().unwrap_or_default();
            let project = entry.project;
            let (total, loaded) = if filters.show_internal {
                // A host older than the count reports none.
                let total = project
                    .root_thread_count_with_internal
                    .max(project.root_thread_count);
                (total, loaded.own + loaded.automated)
            } else {
                (project.root_thread_count, loaded.own)
            };
            (total as usize).saturating_sub(loaded)
        };
        // A folder from history whose threads are all filtered out would be an empty row.
        let listed = |builder: &Builder, entry: &Entry| {
            if filtering {
                !entry.list.is_empty() || entry.contains_active
            } else {
                !entry.list.is_empty()
                    || entry.manual
                    || entry.sticky
                    || remote_for(builder, entry) > 0
            }
        };
        let rule_expanded = |entry: &Entry| {
            entry.project.pinned
                || entry.contains_active
                || entry.list.iter().any(|t| {
                    matches!(
                        t.status,
                        ThreadStatus::Running | ThreadStatus::AwaitingInput
                    )
                })
        };
        let add = |builder: &mut Builder,
                   entry: &Entry,
                   default: bool,
                   suffix: Option<String>,
                   name: Option<String>| {
            let project = entry.project;
            let list = &entry.list;
            let remote = remote_for(builder, entry);
            let explicit = &builder.store.ui.project_expanded;
            let collapsed = !explicit
                .get(&project.path)
                .or_else(|| explicit.get(&path_key(&project.path)))
                .copied()
                .unwrap_or(default);
            let attention = if !collapsed {
                None
            } else if list
                .iter()
                .any(|t| thread_state::attention(t) == Some(Attention::Input))
            {
                Some(Dot::Input)
            } else if list.iter().any(|t| thread_state::has_unseen_failure(t)) {
                Some(Dot::Error)
            } else if list.iter().any(|t| {
                t.status == ThreadStatus::Running || builder.store.unread.contains_key(&t.id)
            }) {
                Some(Dot::Running)
            } else {
                None
            };
            let eligible = |t: &ThreadSummary| {
                path_key(t.cwd.as_deref().unwrap_or_default()) == entry.key
                    && matches!(t.status, ThreadStatus::Idle | ThreadStatus::Error)
                    && !t.archived
                    && !t.pinned
                    && !t.open_question
                    && !t.internal
            };
            let archivable = list.iter().filter(|t| eligible(t)).count();
            let unloaded = !entry.key.is_empty()
                && builder.store.project_cursors.get(&project.path) != Some(&None)
                && project.root_thread_count as usize
                    > builder.loaded.get(&entry.key).map_or(0, |count| count.own);
            let nothing_to_archive = !unloaded && !all.iter().any(|t| eligible(t));
            builder.rows.push(Row::Project {
                path: project.path.clone(),
                name,
                suffix,
                exists: project.exists,
                pinned: project.pinned,
                hidden: project.hidden,
                count: list.len(),
                archivable,
                nothing_to_archive,
                collapsed,
                attention,
            });
            if collapsed {
                return;
            }
            let automated: Vec<&ThreadSummary> = if filters.show_internal {
                list.iter().copied().filter(|t| t.internal).collect()
            } else {
                Vec::new()
            };
            let normal: Vec<&ThreadSummary> = if automated.is_empty() {
                list.clone()
            } else {
                list.iter().copied().filter(|t| !t.internal).collect()
            };
            if list.is_empty() {
                if remote > 0 {
                    builder.rows.push(Row::More {
                        path: project.path.clone(),
                        hidden: 0,
                        remote,
                        expanded: true,
                        flat: false,
                    });
                } else {
                    builder.rows.push(Row::Note {
                        note: if project.exists {
                            Note::NoThreads
                        } else {
                            Note::Missing
                        },
                        in_project: true,
                        nested: false,
                    });
                }
                return;
            }
            let expanded = builder.view.expanded_more.contains(&project.path);
            let active_parent = builder
                .active
                .and_then(|id| builder.store.threads.get(id))
                .and_then(|t| t.parent.as_ref())
                .map(|p| p.thread_id.as_str());
            let active_at = normal.iter().position(|t| {
                Some(t.id.as_str()) == builder.active || Some(t.id.as_str()) == active_parent
            });
            let limit = if expanded {
                normal.len()
            } else {
                PAGE.max(active_at.map_or(0, |at| at + 1))
            };
            for thread in normal.iter().take(limit) {
                builder.thread(thread, true, None);
            }
            let hidden = normal.len().saturating_sub(limit);
            if hidden > 0 || remote > 0 || expanded {
                builder.rows.push(Row::More {
                    path: project.path.clone(),
                    hidden,
                    remote,
                    expanded,
                    flat: false,
                });
            }
            if !automated.is_empty() {
                let group = format!("auto:{}", project.path);
                let open = builder.open_group(
                    &group,
                    automated
                        .iter()
                        .any(|t| Some(t.id.as_str()) == builder.active),
                );
                builder.rows.push(Row::Automated {
                    group,
                    count: automated.len(),
                    open,
                });
                if open {
                    for thread in automated {
                        builder.thread(thread, true, None);
                    }
                }
            }
        };
        let entries: Vec<&Entry> = workspaces
            .iter()
            .filter(|entry| listed(builder, entry))
            .collect();
        let fallback = if entries.iter().any(|entry| rule_expanded(entry)) {
            None
        } else {
            entries.first().map(|entry| entry.key.clone())
        };
        for entry in entries {
            let default = rule_expanded(entry) || fallback.as_deref() == Some(entry.key.as_str());
            let suffix = suffixes.get(entry.project.path.as_str()).cloned();
            add(
                builder,
                entry,
                default,
                suffix,
                Some(entry.project.name.clone()),
            );
        }
        let other_project = Project {
            path: String::new(),
            name: String::new(),
            exists: true,
            pinned: false,
            hidden: false,
            added: false,
            thread_count: 0,
            last_activity_at: None,
            root_thread_count: 0,
            root_thread_count_with_internal: 0,
            last_root_activity_at: None,
            worktree_of: None,
            branch: None,
        };
        let other_entry = (!other.is_empty()).then(|| Entry {
            project: &other_project,
            key: String::new(),
            list: other.clone(),
            latest: other[0].updated_at,
            manual: false,
            sticky: false,
            contains_active: false,
        });
        for (group, list, extra) in [
            (Group::Older, &older, None),
            (Group::Missing, &missing, other_entry.as_ref()),
        ] {
            let mut entries: Vec<&Entry> =
                list.iter().filter(|entry| listed(builder, entry)).collect();
            let has_extra = extra.is_some();
            entries.extend(extra);
            if entries.is_empty() {
                continue;
            }
            let open = builder.open_group(group.key(), false);
            builder.rows.push(Row::Section {
                group,
                count: entries.len(),
                open,
            });
            if !open {
                continue;
            }
            let last = entries.len() - 1;
            for (at, entry) in entries.into_iter().enumerate() {
                if has_extra && at == last {
                    add(builder, entry, false, None, None);
                } else {
                    let suffix = suffixes.get(entry.project.path.as_str()).cloned();
                    add(
                        builder,
                        entry,
                        false,
                        suffix,
                        Some(entry.project.name.clone()),
                    );
                }
            }
        }
        if builder.rows.len() == start && builder.store.threads_loaded {
            let hidden = !filters.show_hidden && projects.iter().any(|project| project.hidden);
            let disabled = all
                .iter()
                .any(|thread| builder.store.agent_disabled(&thread.agent_id));
            let note = if filtering || scoped {
                Some(Note::NoMatches)
            } else {
                (!hidden && !disabled).then_some(Note::NoProjects)
            };
            if let Some(note) = note {
                builder.rows.push(Row::Note {
                    note,
                    in_project: false,
                    nested: false,
                });
            }
            if hidden {
                builder.rows.push(Row::Hint(Hint::Hidden));
            }
            if disabled {
                builder.rows.push(Row::Hint(Hint::Disabled));
            }
        }
    };

    if store.ui.sidebar_order == SidebarOrder::QuickChats {
        quick_section(&mut builder);
        projects_section(&mut builder);
    } else {
        projects_section(&mut builder);
        quick_section(&mut builder);
    }

    if !archived.is_empty() {
        let open = builder.open_group(
            Group::Archived.key(),
            archived.iter().any(|t| Some(t.id.as_str()) == active),
        );
        builder.rows.push(Row::Section {
            group: Group::Archived,
            count: archived.len(),
            open,
        });
        if open {
            let expanded = view.expanded_more.contains(ARCHIVED_KEY);
            let active_at = archived.iter().position(|t| Some(t.id.as_str()) == active);
            let limit = if expanded {
                archived.len()
            } else {
                (PAGE * 2).max(active_at.map_or(0, |at| at + 1))
            };
            let contexts = builder.folder_labels(&archived);
            for (thread, context) in archived.iter().zip(contexts).take(limit) {
                builder.thread(thread, false, context);
            }
            let hidden = archived.len().saturating_sub(limit);
            if hidden > 0 || expanded {
                builder.rows.push(Row::More {
                    path: ARCHIVED_KEY.into(),
                    hidden,
                    remote: 0,
                    expanded,
                    flat: true,
                });
            }
        }
    }
    if store.threads_cursor.is_some() {
        builder.rows.push(Row::LoadAll);
    }
    builder.rows
}

/// The new thread page's folder list (`ProjectPicker.tsx`).
#[derive(Debug, Default, PartialEq)]
pub struct FolderChoices<'a> {
    pub quick: bool,
    pub recent: Vec<&'a Project>,
    /// Quiet longer than the sidebar's activity setting; empty while searching.
    pub older: Vec<&'a Project>,
}

fn activity_at(project: &Project) -> i64 {
    if project.thread_count == 0 {
        project.last_activity_at
    } else {
        project.last_root_activity_at
    }
    .unwrap_or(0)
}

/// Pinned first, then by activity and name. A search needs every term in the name, path or `~`
/// path; otherwise pinned, selected, empty and recently used folders stay above the rest.
pub fn folder_choices<'a>(
    projects: impl IntoIterator<Item = &'a Project>,
    query: &str,
    quick_name: &str,
    home: &str,
    activity_days: u32,
    selected: Option<&str>,
    now: i64,
) -> FolderChoices<'a> {
    let mut list: Vec<&Project> = projects.into_iter().collect();
    list.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| activity_at(b).cmp(&activity_at(a)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let query = query.to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().collect();
    if !terms.is_empty() {
        let holds = |text: String| {
            let text = text.to_lowercase();
            terms.iter().all(|term| text.contains(term))
        };
        list.retain(|p| {
            holds(format!(
                "{} {} {}",
                p.name,
                p.path,
                tilde_path(&p.path, home)
            ))
        });
        // The folder the words name goes above one that only has them in its path.
        let phrase = terms.join(" ");
        list.sort_by_key(|p| {
            let name = p.name.to_lowercase();
            if name == phrase {
                0
            } else if name.starts_with(&phrase) {
                1
            } else if terms.iter().all(|term| name.contains(term)) {
                2
            } else {
                3
            }
        });
        return FolderChoices {
            quick: holds(format!("{quick_name} quick scratch")),
            recent: list,
            older: Vec::new(),
        };
    }
    let cutoff = (activity_days != 0).then(|| now - i64::from(activity_days) * DAY);
    let selected = selected.map(path_key);
    let (recent, older) = list.into_iter().partition(|p| {
        cutoff.is_none_or(|cutoff| {
            p.pinned
                || p.thread_count == 0
                || selected.as_deref() == Some(path_key(&p.path).as_str())
                || activity_at(p) >= cutoff
        })
    });
    FolderChoices {
        quick: true,
        recent,
        older,
    }
}

#[cfg(test)]
mod folder_choice_tests {
    use super::*;

    fn project(path: &str, pinned: bool, threads: u32, at: i64) -> Project {
        Project {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            exists: true,
            pinned,
            hidden: false,
            added: false,
            thread_count: threads,
            last_activity_at: Some(at),
            root_thread_count: threads,
            last_root_activity_at: Some(at),
            root_thread_count_with_internal: threads,
            worktree_of: None,
            branch: None,
        }
    }

    #[test]
    fn older_folders_split_off_and_a_search_spans_them() {
        let now = 40 * DAY;
        let list = [
            project("/home/me/old", false, 1, DAY),
            project("/home/me/new", false, 1, 39 * DAY),
            project("/home/me/pinned", true, 1, DAY),
            project("/home/me/empty", false, 0, DAY),
        ];
        let names = |list: &[&Project]| list.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        let found = folder_choices(&list, "", "Quick chat", "/home/me", 7, None, now);
        assert!(found.quick);
        assert_eq!(names(&found.recent), ["pinned", "new", "empty"]);
        assert_eq!(names(&found.older), ["old"]);
        let found = folder_choices(&list, "", "Quick chat", "/home/me", 0, None, now);
        assert!(found.older.is_empty());
        let chosen = Some("/home/me/old");
        let found = folder_choices(&list, "", "Quick chat", "/home/me", 7, chosen, now);
        assert!(found.older.is_empty());
        let found = folder_choices(&list, "~/ old", "Quick chat", "/home/me", 7, None, now);
        assert_eq!(
            (found.quick, names(&found.recent)),
            (false, vec!["old".to_owned()])
        );
        let list = [
            project("/clients/webshop-api/services/api", false, 1, now),
            project("/work/webshop/billing", false, 1, now),
            project("/work/webshop", false, 1, 0),
            project("/work/webshop-old", false, 1, 0),
        ];
        let found = folder_choices(&list, "webshop", "Quick chat", "/home/me", 7, None, now);
        assert_eq!(
            names(&found.recent),
            ["webshop", "webshop-old", "api", "billing"]
        );
        let found = folder_choices(&list, "scratch", "Quick chat", "/home/me", 7, None, now);
        assert_eq!((found.quick, found.recent.len()), (true, 0));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::Init, thread_state::tests::summary};

    fn project(path: &str) -> Project {
        Project {
            path: path.into(),
            name: basename(path).into(),
            exists: true,
            pinned: false,
            hidden: false,
            added: false,
            thread_count: 1,
            last_activity_at: Some(0),
            root_thread_count: 1,
            last_root_activity_at: Some(0),
            root_thread_count_with_internal: 1,
            worktree_of: None,
            branch: None,
        }
    }

    #[test]
    fn offers_to_load_only_sessions_the_project_listing_can_return() {
        let mut store = Store::new(Init {
            visible: true,
            now: 100 * DAY,
            ..Init::default()
        });
        store.threads_loaded = true;
        let mut folder = project("/code/a");
        folder.pinned = true;
        // One session of the user's own and four linked children of it.
        folder.thread_count = 5;
        folder.root_thread_count_with_internal = 1;
        store.projects = vec![folder];
        let add = |store: &mut Store, id: &str, internal: bool| {
            let mut thread = summary(id);
            thread.cwd = Some("/code/a".into());
            thread.internal = internal;
            store.threads.insert(thread.id.clone(), thread);
        };
        add(&mut store, "own", false);
        let remote = |store: &Store| {
            rows(store, &ViewState::default(), 100 * DAY)
                .iter()
                .find_map(|row| match row {
                    Row::More { remote, .. } => Some(*remote),
                    _ => None,
                })
        };
        for show_internal in [false, true] {
            store.filters.show_internal = show_internal;
            assert_eq!(remote(&store), None);
        }

        store.projects[0].root_thread_count_with_internal = 3;
        add(&mut store, "automated", true);
        assert_eq!(remote(&store), Some(1));
        store.filters.show_internal = false;
        assert_eq!(
            remote(&store),
            None,
            "an automated one does not stand for an own one"
        );
        store.projects[0].root_thread_count = 2;
        assert_eq!(remote(&store), Some(1));

        // A host older than the count reports none.
        store.filters.show_internal = true;
        store.projects[0].root_thread_count_with_internal = 0;
        store.projects[0].root_thread_count = 3;
        assert_eq!(remote(&store), Some(1));
    }

    #[test]
    fn knows_quick_chat_and_scratch_folders() {
        for path in [
            r"C:\Users\me\Documents\Codex\2026-01-02\x",
            "/home/me/.codex/worktrees/abc",
            r"C:\Users\me\AppData\Roaming\Claude\scratch-workspaces\a",
            "/x/Claude-Data/p/scratch-workspaces/a",
            r"D:\me\.verre\scratch",
            "",
        ] {
            assert!(quick_chat_path(path, None), "{path}");
        }
        assert!(!quick_chat_path("/home/me/code", None));
        assert!(is_scratch_or_temp(r"D:\p\.orchestra\wt"));
        assert!(is_scratch_or_temp("/tmp/x"));
        assert!(is_scratch_or_temp("/a/scratch-1"));
        assert!(!is_scratch_or_temp("/a/template"));
    }

    #[test]
    fn groups_attention_projects_quick_chats_and_archived() {
        let mut store = Store::new(Init {
            visible: true,
            now: 100 * DAY,
            ..Init::default()
        });
        store.projects = vec![project("/code/a"), project("/code/b")];
        store.threads_loaded = true;
        let mut add = |id: &str, cwd: &str, edit: fn(&mut ThreadSummary)| {
            let mut thread = summary(id);
            thread.cwd = Some(cwd.into());
            thread.updated_at = 100 * DAY;
            edit(&mut thread);
            store.threads.insert(thread.id.clone(), thread);
        };
        add("waiting", "/code/a", |t| {
            t.status = ThreadStatus::AwaitingInput
        });
        add("plain", "/code/a", |_| {});
        add("old", "/code/b", |t| t.updated_at = 1);
        add("quick", "", |_| {});
        add("gone", "/code/a", |t| t.archived = true);
        let rows = rows(&store, &ViewState::default(), 100 * DAY);
        let shape: Vec<String> = rows
            .iter()
            .map(|row| match row {
                Row::Heading { heading, .. } => format!("# {heading:?}"),
                Row::Project {
                    path, collapsed, ..
                } => format!("p {path} {collapsed}"),
                Row::Thread { id, .. } => format!("t {id}"),
                Row::Section { group, open, .. } => format!("s {group:?} {open}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "# Active",
                "t waiting",
                "# Projects",
                "p /code/a false",
                "t plain",
                "t waiting",
                "s Older false",
                "# Quick",
                "t quick",
                "s Archived false",
            ]
        );
    }

    #[test]
    fn an_added_project_stays_when_empty_and_a_lost_worktree_keeps_its_repository() {
        let mut store = listed_store();
        let mut added = project("/code/emptied");
        added.added = true;
        let mut lost = project("/code/app-fix");
        lost.worktree_of = Some("/code/app".into());
        lost.branch = Some("fix".into());
        store.projects = vec![added, project("/code/other"), project("/code/app"), lost];
        add(&mut store, "done", "/code/emptied", |t| t.archived = true);
        add(&mut store, "gone", "/code/other", |t| t.archived = true);
        add(&mut store, "side", "/code/app-fix", |_| {});
        let rows = rows(&store, &ViewState::default(), 100 * DAY);
        let projects: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Project { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(projects, ["/code/app", "/code/emptied"]);
        assert!(rows.iter().any(|row| matches!(
            row,
            Row::Thread { id, branch, .. } if id == "side" && branch.as_deref() == Some("fix")
        )));
    }

    #[test]
    fn a_thread_listed_twice_gets_two_keys() {
        let mut store = Store::new(Init {
            visible: true,
            now: 100 * DAY,
            ..Init::default()
        });
        store.projects = vec![project("/code/a")];
        store.threads_loaded = true;
        let mut pinned = summary("pinned");
        pinned.cwd = Some("/code/a".into());
        pinned.updated_at = 100 * DAY;
        pinned.pinned = true;
        pinned.child_count = 1;
        let mut child = summary("child");
        child.parent = Some(verre_proto::ThreadParent {
            thread_id: "pinned".into(),
            call_id: None,
            confidence: verre_proto::LinkConfidence::Exact,
        });
        store.threads.insert(pinned.id.clone(), pinned);
        store.threads.insert(child.id.clone(), child);
        let view = ViewState {
            children_open: HashSet::from(["pinned".to_owned()]),
            ..ViewState::default()
        };
        let rows = rows(&store, &view, 100 * DAY);
        let listed = |id: &str| {
            rows.iter()
                .filter(|row| matches!(row, Row::Thread { id: found, .. } if found == id))
                .count()
        };
        assert_eq!((listed("pinned"), listed("child")), (2, 2));
        let keys = row_keys(&rows);
        assert_eq!(keys.len(), rows.len());
        assert_eq!(keys.iter().collect::<HashSet<_>>().len(), rows.len());
        assert!(keys.contains(&"Pinned/thread pinned ".to_owned()));
        assert!(keys.contains(&"project /code/a/thread pinned ".to_owned()));
    }

    #[test]
    fn rows_keep_their_places_while_the_pointer_moves() {
        let mut store = listed_store();
        store.projects = vec![project("/code/a")];
        add(&mut store, "one", "/code/a", |t| t.updated_at += 2);
        add(&mut store, "two", "/code/a", |t| t.updated_at += 1);
        let ids = |store: &Store, view: &ViewState| -> Vec<String> {
            rows(store, view, 100 * DAY)
                .into_iter()
                .filter_map(|row| match row {
                    Row::Thread { id, .. } => Some(id),
                    _ => None,
                })
                .collect()
        };
        let mut view = ViewState::default();
        let before = rows(&store, &view, 100 * DAY);
        view.frozen = Some(Frozen::new(&store, &before));
        add(&mut store, "two", "/code/a", |t| {
            t.updated_at += 9;
            t.status = verre_proto::ThreadStatus::Running;
        });
        assert_eq!(ids(&store, &view), ["one", "two"]);
        view.frozen = None;
        assert_eq!(ids(&store, &view), ["two", "two", "one"]);
    }

    fn listed_store() -> Store {
        let mut store = Store::new(Init {
            visible: true,
            now: 100 * DAY,
            ..Init::default()
        });
        store.threads_loaded = true;
        store
    }

    fn add(store: &mut Store, id: &str, cwd: &str, edit: impl FnOnce(&mut ThreadSummary)) {
        let mut thread = summary(id);
        thread.cwd = Some(cwd.into());
        thread.updated_at = 100 * DAY;
        edit(&mut thread);
        store.threads.insert(thread.id.clone(), thread);
    }

    #[test]
    fn an_empty_projects_list_says_why() {
        let mut store = listed_store();
        let mut hidden = project("/code/a");
        hidden.hidden = true;
        store.projects = vec![hidden];
        let listed = rows(&store, &ViewState::default(), 100 * DAY);
        assert!(listed.contains(&Row::Hint(Hint::Hidden)));
        assert!(!listed.iter().any(|row| matches!(
            row,
            Row::Note {
                note: Note::NoProjects,
                ..
            }
        )));
        store.projects.clear();
        let listed = rows(&store, &ViewState::default(), 100 * DAY);
        assert!(listed.iter().any(|row| matches!(
            row,
            Row::Note {
                note: Note::NoProjects,
                ..
            }
        )));
    }

    #[test]
    fn the_open_thread_shows_whatever_the_filters_say() {
        let mut store = listed_store();
        store.projects = vec![project("/code/a")];
        add(&mut store, "started", "/code/a", |_| {});
        store.filters.agent_ids = vec!["other".into()];
        let listed = |store: &Store| {
            rows(store, &ViewState::default(), 100 * DAY)
                .iter()
                .any(|row| matches!(row, Row::Thread { id, .. } if id == "started"))
        };
        assert!(!listed(&store));
        store.navigate(crate::store::Route::Thread("started".into()), false);
        assert!(listed(&store));
    }

    #[test]
    fn a_row_opened_from_active_keeps_its_place_and_is_highlighted_once() {
        let mut store = listed_store();
        store.projects = vec![project("/code/a")];
        add(&mut store, "first", "/code/a", |t| {
            t.status = ThreadStatus::Running;
            t.created_at = Some(2);
        });
        add(&mut store, "second", "/code/a", |t| {
            t.status = ThreadStatus::Running;
            t.created_at = Some(1);
            t.updated_at = 101 * DAY;
        });
        add(&mut store, "read", "/code/a", |_| {});
        store.navigate(crate::store::Route::Thread("read".into()), false);
        let view = ViewState {
            held: Some(("read".into(), 1)),
            ..ViewState::default()
        };
        let listed = rows(&store, &view, 100 * DAY);
        let active: Vec<&str> = listed
            .iter()
            .filter_map(|row| match row {
                Row::Thread {
                    id, slot: Some(_), ..
                } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(active, ["first", "read", "second"]);
        assert!(listed.iter().any(|row| matches!(
            row,
            Row::Thread { id, slot: None, echo: true, .. } if id == "read"
        )));
        let mut view = view;
        view.follow(Some("read"));
        assert!(view.held.is_some());
        view.follow(Some("first"));
        assert!(view.held.is_none(), "it does not return when opened again");
    }
}
