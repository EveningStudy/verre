//! What the command palette lists and how typed text matches it, ported from
//! `apps/web/src/components/CommandPalette.tsx`.

use verre_proto::{rpc::SearchHit, ThreadSummary};

use crate::{
    format::path_key,
    keyboard::Command,
    store::{Route, Store},
    thread_state,
};

/// Recent threads listed while nothing is typed.
const RECENT: usize = 8;

const THEME_WORDS: [&str; 24] = [
    "theme",
    "themes",
    "palette",
    "color",
    "colour",
    "appearance",
    "主题",
    "配色",
    "颜色",
    "外观",
    "皮肤",
    "主題",
    "顏色",
    "外觀",
    "テーマ",
    "外観",
    "테마",
    "외관",
    "tema",
    "apariencia",
    "thema",
    "design",
    "thème",
    "apparence",
];

const PAPER_WORDS: [&str; 15] = [
    "paper",
    "warm",
    "parchment",
    "sepia",
    "yellow",
    "纸",
    "暖",
    "黄",
    "护眼",
    "书",
    "紙",
    "和紙",
    "종이",
    "papel",
    "papier",
];

/// A leading `>` or `＞` searches actions and themes only.
pub fn commands_only(query: &str) -> bool {
    query.trim_start().starts_with(['>', '＞'])
}

/// The text after the `>`, ready to match.
pub fn command_query(query: &str) -> String {
    let mut chars = query.trim_start().chars();
    chars.next();
    chars.as_str().trim().to_lowercase()
}

/// What to find inside a thread opened from a search: a quoted phrase, else the longest word.
pub fn find_term(query: &str) -> &str {
    let mut rest = query;
    while let Some(open) = rest.find('"') {
        rest = &rest[open + 1..];
        let phrase = &rest[..rest.find('"').unwrap_or(rest.len())];
        if !phrase.is_empty() {
            if !phrase.trim().is_empty() {
                return phrase.trim();
            }
            break;
        }
    }
    query.split_whitespace().fold("", |best, word| {
        if word.chars().count() > best.chars().count() {
            word
        } else {
            best
        }
    })
}

/// Every word of `query` appears in the title or the keywords.
pub fn matches_action(query: &str, title: &str, keywords: &str) -> bool {
    let hay = format!("{title} {keywords}").to_lowercase();
    query.split_whitespace().all(|part| hay.contains(part))
}

/// Whether the query is written with Chinese characters, so Chinese theme names apply too.
pub fn has_cjk(query: &str) -> bool {
    query
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// A theme as the palette matches it.
#[derive(Debug, Clone)]
pub struct ThemeName<'a> {
    pub id: &'a str,
    /// Its name in each language that applies.
    pub names: Vec<&'a str>,
    pub paper: bool,
}

/// The themes whose name, id or category matches, by position.
pub fn match_themes(query: &str, themes: &[ThemeName]) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut words = query.split_whitespace().peekable();
    let prefixed = words.peek().is_some_and(|word| THEME_WORDS.contains(word));
    if prefixed {
        words.next();
    }
    let q = words.collect::<Vec<_>>().join(" ");
    if prefixed && q.is_empty() {
        return (0..themes.len()).collect();
    }
    let short_ascii = q.chars().count() < 2 && q.chars().all(|c| (' '..='~').contains(&c));
    if q.is_empty() || short_ascii {
        return Vec::new();
    }
    let paper = PAPER_WORDS.iter().any(|word| q.contains(word));
    themes
        .iter()
        .enumerate()
        .filter(|(_, theme)| {
            theme
                .names
                .iter()
                .any(|name| name.to_lowercase().contains(&q))
                || theme.id.contains(&q)
                || (paper && theme.paper)
        })
        .map(|(index, _)| index)
        .collect()
}

/// A search snippet as runs of text, `true` for matches. The core escapes the text and wraps
/// matches in `<mark>`; nothing else is markup.
pub fn snippet_parts(html: &str) -> Vec<(String, bool)> {
    let mut parts = Vec::new();
    let mut rest = html;
    while let Some(open) = rest.find("<mark>") {
        let inner = &rest[open + 6..];
        let Some(close) = inner.find("</mark>") else {
            break;
        };
        if open > 0 {
            parts.push((decode(&rest[..open]), false));
        }
        parts.push((decode(&inner[..close]), true));
        rest = &inner[close + 7..];
    }
    if !rest.is_empty() {
        parts.push((decode(rest), false));
    }
    parts
}

fn decode(text: &str) -> String {
    const ENTITIES: [(&str, char); 6] = [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&#x27;", '\''),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match ENTITIES.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, c)) => {
                out.push(*c);
                rest = &rest[name.len()..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Whether the thread's project is shown: hidden ones stay out unless asked for.
pub fn visible(store: &Store, thread: &ThreadSummary) -> bool {
    store.filters.show_hidden
        || !store
            .hidden_project_keys()
            .contains(&path_key(thread.cwd.as_deref().unwrap_or_default()))
}

/// The threads listed before anything is typed, newest first.
pub fn recent(store: &Store) -> Vec<&ThreadSummary> {
    let hidden = store.hidden_project_keys();
    let mut threads: Vec<&ThreadSummary> = store
        .threads
        .values()
        .filter(|thread| {
            thread.parent.is_none()
                && !thread.archived
                && !thread_state::is_catalog_stub(thread)
                && (store.filters.show_internal || !thread.internal)
                && (store.filters.show_hidden
                    || !hidden.contains(&path_key(thread.cwd.as_deref().unwrap_or_default())))
        })
        .collect();
    threads.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    threads.truncate(RECENT);
    threads
}

/// The search hits to list, each with the thread as currently known.
pub fn visible_hits<'a>(
    store: &'a Store,
    hits: &'a [SearchHit],
) -> Vec<(&'a ThreadSummary, &'a SearchHit)> {
    known_hits(store, hits)
        .filter(|(thread, _)| visible(store, thread))
        .collect()
}

/// Those left out because their project is hidden, for a reader who asks to see them.
pub fn hidden_hits<'a>(
    store: &'a Store,
    hits: &'a [SearchHit],
) -> Vec<(&'a ThreadSummary, &'a SearchHit)> {
    known_hits(store, hits)
        .filter(|(thread, _)| !visible(store, thread))
        .collect()
}

fn known_hits<'a>(
    store: &'a Store,
    hits: &'a [SearchHit],
) -> impl Iterator<Item = (&'a ThreadSummary, &'a SearchHit)> {
    hits.iter()
        .filter(|hit| !thread_state::is_excluded_codex(&hit.thread))
        .map(move |hit| {
            (
                store.threads.get(&hit.thread.id).unwrap_or(&hit.thread),
                hit,
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    NewThread,
    ToggleSidebar,
    /// Another machine; `None` is this computer.
    SwitchHost(Option<String>),
    NavBack,
    NavForward,
    Changes,
    RawLog,
    Pin(bool),
    Archive(bool),
    CopyMarkdown,
    ExportMarkdown,
    OpenEditor,
    OpenTerminal,
    OpenFolder,
    Attach,
    Detach,
    Settings,
    ToggleTheme,
    BrowseThemes,
}

impl Action {
    /// The words it is found by besides its title.
    pub fn keywords(&self) -> &'static str {
        match self {
            Action::NewThread => "new chat thread start 新建 对话",
            Action::ToggleSidebar => "sidebar toggle 侧栏 侧边栏",
            Action::SwitchHost(_) => "host server computer switch 主机 服务器 切换 本机",
            Action::NavBack => "back previous history 后退 返回 上一个",
            Action::NavForward => "forward next history 前进 下一个",
            Action::Changes => "changes diff git 变更 改动 差异",
            Action::RawLog => "raw wire log protocol 原始 日志 报文",
            Action::Pin(_) => "pin unpin 置顶 取消置顶",
            Action::Archive(_) => "archive unarchive 归档 取消归档",
            Action::CopyMarkdown => "copy markdown transcript conversation 复制 对话 导出",
            Action::ExportMarkdown => "export save download markdown conversation 导出 保存 对话",
            Action::OpenEditor => "open editor vscode ide 编辑器 打开",
            Action::OpenTerminal => "open terminal shell 终端 打开",
            Action::OpenFolder => "open folder finder explorer 文件夹 目录 打开",
            Action::Attach => "attach resume connect",
            Action::Detach => "detach release process 释放 进程",
            Action::Settings => "settings preferences 设置 偏好",
            Action::ToggleTheme => "theme dark light mode 主题 深色 浅色 暗黑",
            Action::BrowseThemes => "themes appearance palette 主题 外观 配色",
        }
    }

    /// The shortcut shown beside it.
    pub fn command(&self) -> Option<Command> {
        match self {
            Action::NewThread => Some(Command::NewThread),
            Action::ToggleSidebar => Some(Command::Sidebar),
            Action::NavBack => Some(Command::NavBack),
            Action::NavForward => Some(Command::NavForward),
            Action::Changes => Some(Command::Changes),
            Action::RawLog => Some(Command::RawLog),
            _ => None,
        }
    }
}

/// The actions on offer now, in the order they are listed.
pub fn actions(store: &Store) -> Vec<Action> {
    let mut actions = vec![Action::NewThread, Action::ToggleSidebar];
    if !store.hosts.is_empty() {
        if store.host.is_some() {
            actions.push(Action::SwitchHost(None));
        }
        actions.extend(
            store
                .hosts
                .iter()
                .filter(|host| store.host.as_deref() != Some(host.id.as_str()))
                .map(|host| Action::SwitchHost(Some(host.id.clone()))),
        );
    }
    if store.can_go_back() {
        actions.push(Action::NavBack);
    }
    if store.can_go_forward() {
        actions.push(Action::NavForward);
    }
    let thread = match &store.route {
        Route::Thread(id) => store
            .threads
            .get(id)
            .or_else(|| store.open.get(id).map(|open| &open.summary)),
        _ => None,
    };
    if let Some(thread) = thread {
        actions.extend([
            Action::Changes,
            Action::RawLog,
            Action::Pin(thread.pinned),
            Action::Archive(thread.archived),
        ]);
        if store
            .open
            .get(&thread.id)
            .is_some_and(|open| !open.items.is_empty())
        {
            actions.extend([Action::CopyMarkdown, Action::ExportMarkdown]);
        }
        let local = store.app.as_ref().is_some_and(|app| !app.remote_client);
        if local
            && thread
                .cwd
                .as_deref()
                .is_some_and(|cwd| !cwd.trim().is_empty())
        {
            actions.extend([Action::OpenEditor, Action::OpenTerminal, Action::OpenFolder]);
        }
        if !thread.live && thread.resumable && !thread.archived {
            actions.push(Action::Attach);
        }
        if thread.live {
            actions.push(Action::Detach);
        }
    }
    actions.extend([Action::Settings, Action::ToggleTheme, Action::BrowseThemes]);
    actions
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::SettingsSection;

    fn thread(id: &str, patch: serde_json::Value) -> ThreadSummary {
        let mut value = json!({
            "id": id, "agentId": "codex", "nativeId": id, "title": id, "source": "verre",
            "createdAt": 1, "updatedAt": 1, "status": "idle", "resumable": true,
            "live": false, "parent": null, "childCount": 0, "archived": false, "preview": null,
            "cwd": null, "origin": null, "model": null,
        });
        for (key, v) in patch.as_object().unwrap() {
            value[key] = v.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_search_finds_the_quoted_phrase_else_the_longest_word() {
        assert_eq!(find_term("see \"two words\" here"), "two words");
        assert_eq!(find_term("\"unclosed phrase"), "unclosed phrase");
        assert_eq!(find_term("a longest of the words"), "longest");
        assert_eq!(find_term("aa bb"), "aa");
        assert_eq!(find_term("\"\" empty"), "empty");
        assert_eq!(find_term("   "), "");
    }

    #[test]
    fn a_leading_angle_bracket_searches_commands_with_every_word() {
        assert!(commands_only("  >归档"));
        assert!(commands_only("＞x"));
        assert!(!commands_only("a > b"));
        assert_eq!(command_query(" >  New Thread "), "new thread");
        assert!(matches_action("new 对话", "New thread", "新建 对话"));
        assert!(!matches_action("new pin", "New thread", "新建 对话"));
        assert!(matches_action("", "anything", ""));
    }

    #[test]
    fn themes_match_names_ids_and_the_paper_category() {
        let themes = [
            ThemeName {
                id: "verre",
                names: vec!["Verre"],
                paper: false,
            },
            ThemeName {
                id: "parchment",
                names: vec!["Parchment", "羊皮纸"],
                paper: true,
            },
            ThemeName {
                id: "custom-1",
                names: vec!["My theme"],
                paper: false,
            },
        ];
        assert_eq!(match_themes("theme", &themes), [0, 1, 2]);
        assert_eq!(match_themes("主题", &themes), [0, 1, 2]);
        assert_eq!(match_themes("theme verre", &themes), [0]);
        assert_eq!(match_themes("v", &themes), Vec::<usize>::new());
        assert_eq!(match_themes("纸", &themes), [1]);
        assert_eq!(match_themes("warm", &themes), [1]);
        assert_eq!(match_themes("custom", &themes), [2]);
        assert_eq!(match_themes("", &themes), Vec::<usize>::new());
    }

    #[test]
    fn snippets_split_at_marks_and_decode_entities() {
        assert_eq!(
            snippet_parts("a &lt;b&gt; <mark>c&amp;d</mark> &quot;e&#x27;"),
            [
                ("a <b> ".to_owned(), false),
                ("c&d".to_owned(), true),
                (" \"e'".to_owned(), false),
            ]
        );
        assert_eq!(
            snippet_parts("&amp;lt; & x"),
            [("&lt; & x".to_owned(), false)]
        );
    }

    #[test]
    fn recent_threads_leave_out_children_archived_stubs_internal_and_hidden() {
        let mut store = Store::default();
        for (id, at, patch) in [
            ("a", 3, json!({})),
            ("b", 9, json!({"archived": true})),
            ("c", 8, json!({"internal": true})),
            (
                "d",
                7,
                json!({"parent": {"threadId": "a", "confidence": "exact"}}),
            ),
            ("e", 6, json!({"origin": "Codex desktop catalog (cloud)"})),
            ("f", 5, json!({"cwd": "/hidden"})),
            ("g", 4, json!({})),
        ] {
            let mut summary = thread(id, patch);
            summary.updated_at = at;
            store.threads.insert(id.into(), summary);
        }
        store.projects =
            vec![
                serde_json::from_value(json!({"path": "/hidden", "name": "h", "exists": true, "hidden": true, "pinned": false, "quickChat": false, "threadCount": 0}))
                    .unwrap(),
            ];
        let ids =
            |store: &Store| -> Vec<String> { recent(store).iter().map(|t| t.id.clone()).collect() };
        assert_eq!(ids(&store), ["g", "a"]);
        store.filters.show_internal = true;
        store.filters.show_hidden = true;
        assert_eq!(ids(&store), ["c", "f", "g", "a"]);
    }

    #[test]
    fn hits_of_hidden_projects_are_listed_apart() {
        let mut store = Store::default();
        store.projects =
            vec![
                serde_json::from_value(json!({"path": "/hidden", "name": "h", "exists": true, "hidden": true, "pinned": false, "quickChat": false, "threadCount": 0}))
                    .unwrap(),
            ];
        let hits: Vec<SearchHit> = [("a", "/shown"), ("b", "/hidden")]
            .map(|(id, cwd)| SearchHit {
                thread: thread(id, json!({ "cwd": cwd })),
                item_id: None,
                snippet: String::new(),
            })
            .into();
        let ids = |found: Vec<(&ThreadSummary, &SearchHit)>| -> Vec<String> {
            found.iter().map(|(t, _)| t.id.clone()).collect()
        };
        assert_eq!(ids(visible_hits(&store, &hits)), ["a"]);
        assert_eq!(ids(hidden_hits(&store, &hits)), ["b"]);
        store.filters.show_hidden = true;
        assert_eq!(ids(visible_hits(&store, &hits)), ["a", "b"]);
        assert!(hidden_hits(&store, &hits).is_empty());
    }

    #[test]
    fn actions_follow_the_web_order_and_the_open_thread() {
        let mut store = Store::default();
        assert_eq!(
            actions(&store),
            [
                Action::NewThread,
                Action::ToggleSidebar,
                Action::Settings,
                Action::ToggleTheme,
                Action::BrowseThemes,
            ]
        );
        store.app = Some(
            serde_json::from_value(json!({
                "version": "0", "protocolVersion": 1, "platform": "windows", "hostname": "pc",
                "homeDir": "C:/u", "dataDir": "C:/u/.verre", "quickChatDirs": [],
                "remoteClient": false,
            }))
            .unwrap(),
        );
        store.threads.insert(
            "t".into(),
            thread("t", json!({"cwd": "C:/p", "pinned": true, "live": true})),
        );
        store.navigate(Route::Settings(SettingsSection::General), false);
        store.navigate(Route::Thread("t".into()), false);
        assert_eq!(
            actions(&store),
            [
                Action::NewThread,
                Action::ToggleSidebar,
                Action::NavBack,
                Action::Changes,
                Action::RawLog,
                Action::Pin(true),
                Action::Archive(false),
                Action::OpenEditor,
                Action::OpenTerminal,
                Action::OpenFolder,
                Action::Detach,
                Action::Settings,
                Action::ToggleTheme,
                Action::BrowseThemes,
            ]
        );
        let summary = store.threads.get_mut("t").unwrap();
        summary.live = false;
        summary.cwd = None;
        assert!(actions(&store).contains(&Action::Attach));
        assert!(!actions(&store).contains(&Action::OpenEditor));
    }
}
