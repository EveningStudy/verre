//! The command palette: recent threads, actions and themes, and full-text search over every
//! thread (`apps/web/src/components/CommandPalette.tsx`).

use std::{rc::Rc, time::Duration};

use gpui_kit::base::input::{Enter, MoveDown, MoveUp};
use gpui_kit::component::{
    WindowExt as _,
    dialog::DialogId,
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use verre_client::{
    format::project_label,
    i18n,
    palette::{self, Action, ThemeName},
    sidebar::is_quick_chat_folder,
    store::{RightDrawer, Route, SettingsSection},
    theme as palettes,
};
use verre_proto::{
    ThreadSummary,
    rpc::{OpenTarget, SearchHit, SearchResult},
};

use super::widgets::dp;
use super::{actions as app, export, keys, sidebar, widgets};
use crate::{model::Model, theme};

const DEBOUNCE: Duration = Duration::from_millis(120);
const HITS: u32 = 30;
/// Asked for once the reader wants the hidden projects' matches, so that those are all listed.
const ALL_HITS: u32 = 500;

/// Everything the results of one search depend on.
#[derive(Clone, PartialEq)]
struct SearchKey {
    query: String,
    hidden: bool,
    revealed: bool,
    internal: bool,
    hidden_projects: Vec<String>,
}

type Run = Rc<dyn Fn(&mut Window, &mut App)>;

enum Mark {
    Agent(String),
    Icon(&'static str),
    Theme(Hsla, Hsla, Hsla),
}

struct Entry {
    key: String,
    mark: Mark,
    title: String,
    context: Option<String>,
    snippet: Option<Vec<(String, bool)>>,
    meta: Option<String>,
    /// `None` lists the hidden projects' matches too and leaves the palette open.
    run: Option<Run>,
}

struct Section {
    label: &'static str,
    entries: Vec<Entry>,
}

pub struct PaletteClosed;

pub struct PaletteView {
    model: Entity<Model>,
    input: Entity<InputState>,
    dialog: Option<DialogId>,
    active: usize,
    /// The latest answer and what it answered.
    results: Option<(SearchKey, Result<SearchResult, String>)>,
    /// The reader asked for the hidden projects' matches of what is typed.
    revealed: bool,
    asked: Option<SearchKey>,
    search: Option<Task<()>>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PaletteClosed> for PaletteView {}

impl PaletteView {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = model.read(cx).store.tr("palette.placeholder");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.revealed = false;
                    this.active = 0;
                    this.scroll.scroll_to_item(0);
                    this.refresh_search(cx);
                    cx.notify();
                }
            }),
            cx.observe(&model, |this, _, cx| {
                this.refresh_search(cx);
                cx.notify();
            }),
        ];
        Self {
            model,
            input,
            dialog: None,
            active: 0,
            results: None,
            revealed: false,
            asked: None,
            search: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Opens the palette in a dialog over the window.
    pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        let view = cx.new(|cx| Self::new(model, window, cx));
        let body = view.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            let zoom = window.rem_size() / px(16.);
            let height = window.viewport_size().height;
            let closed = body.clone();
            dialog
                .close_button(false)
                .overlay_closable(true)
                .margin_top((height * 0.12).max(px(16.)))
                .w(px(576. * zoom))
                .p_0()
                .bg(theme::color(cx, "popover"))
                .rounded(px(16. * zoom))
                .on_close(move |_, _, cx| closed.update(cx, |_, cx| cx.emit(PaletteClosed)))
                .child(body.clone())
        });
        view.update(cx, |this, cx| {
            this.dialog = Some(id);
            this.input.update(cx, |input, cx| input.focus(window, cx));
        });
        view
    }

    /// Closes the dialog, giving focus back to where it was.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.dialog.take() {
            window.close_dialog_by_id(id, cx);
            cx.emit(PaletteClosed);
        }
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    fn search_key(&self, cx: &App) -> Option<SearchKey> {
        let query = self.query(cx);
        if palette::commands_only(&query) || query.trim().is_empty() {
            return None;
        }
        let store = &self.model.read(cx).store;
        let mut hidden_projects: Vec<String> = store.hidden_project_keys().into_iter().collect();
        hidden_projects.sort();
        Some(SearchKey {
            query: query.trim().to_owned(),
            hidden: store.filters.show_hidden,
            revealed: self.revealed,
            internal: store.filters.show_internal,
            hidden_projects,
        })
    }

    fn refresh_search(&mut self, cx: &mut Context<Self>) {
        let key = self.search_key(cx);
        if key == self.asked {
            return;
        }
        self.asked = key.clone();
        self.search = key.map(|key| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(DEBOUNCE).await;
                let params = serde_json::json!({
                    "query": key.query, "limit": if key.revealed { ALL_HITS } else { HITS },
                    "includeHidden": key.hidden || key.revealed, "includeInternal": key.internal,
                });
                let Ok(receiver) = this.update(cx, |this, cx| {
                    this.model.update(cx, |model, cx| {
                        model.ask::<SearchResult>(cx, "search.threads", params)
                    })
                }) else {
                    return;
                };
                let Ok(result) = receiver.await else {
                    return;
                };
                let _ = this.update(cx, |this, cx| {
                    this.results = Some((key, result.map_err(|error| error.message)));
                    if this.revealed {
                        this.move_active(0, cx);
                    }
                    cx.notify();
                });
            })
        });
    }

    /// The results for what is typed now.
    fn current(&self, cx: &App) -> Option<&Result<SearchResult, String>> {
        let key = self.search_key(cx)?;
        self.results
            .as_ref()
            .filter(|(answered, _)| *answered == key)
            .map(|(_, result)| result)
    }

    fn reveal_entry(&self, hidden: u32, cx: &App) -> Entry {
        let store = &self.model.read(cx).store;
        Entry {
            key: "reveal-hidden".into(),
            mark: Mark::Icon("eye"),
            title: store.trv("palette.hiddenHits", &[("n", &hidden.to_string())]),
            context: None,
            snippet: None,
            meta: None,
            run: None,
        }
    }

    /// The highlight stays where the asking row was, which the first hidden match takes.
    fn reveal(&mut self, cx: &mut Context<Self>) {
        self.revealed = true;
        self.refresh_search(cx);
        cx.notify();
    }

    // --- entries --------------------------------------------------------------------------------

    fn thread_entry(
        &self,
        thread: &ThreadSummary,
        snippet: Option<Vec<(String, bool)>>,
        hit: Option<(String, String)>,
        cx: &App,
    ) -> Entry {
        let model = self.model.read(cx);
        let store = &model.store;
        let agent = store
            .agents
            .iter()
            .find(|a| a.id == thread.agent_id)
            .map_or_else(|| thread.agent_id.clone(), |a| a.name.clone());
        let cwd = thread.cwd.as_deref().filter(|cwd| !cwd.is_empty());
        let quick =
            cwd.is_some_and(|cwd| is_quick_chat_folder(cwd, &store.projects, store.app.as_ref()));
        let place = if quick {
            Some(store.tr("sidebar.quickChats").to_owned())
        } else {
            cwd.map(|cwd| project_label(&store.projects, cwd))
        };
        let archived = thread
            .archived
            .then(|| store.tr("sidebar.archived").to_owned());
        let context = [Some(agent), place, archived]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let (id, entity) = (thread.id.clone(), self.model.clone());
        Entry {
            key: thread.id.clone(),
            mark: Mark::Agent(thread.agent_id.clone()),
            title: thread.label().to_owned(),
            context: Some(context),
            snippet,
            meta: Some(sidebar::ago(model, thread.updated_at)),
            run: Some(Rc::new(move |_, cx| {
                let (id, hit) = (id.clone(), hit.clone());
                entity.update(cx, |model, cx| {
                    model.act(cx, |store| {
                        store.navigate(Route::Thread(id.clone()), false);
                        if let Some((item, term)) = hit {
                            store.open_find(&id, Some(term), Some(item));
                        }
                    })
                });
            })),
        }
    }

    fn theme_entries(&self, query: &str, cx: &App) -> Vec<Entry> {
        let model = self.model.read(cx);
        let store = &model.store;
        let custom: Vec<(&str, &str)> = store
            .ui
            .custom_themes
            .iter()
            .filter_map(|theme| {
                Some((
                    theme.get("id")?.as_str()?,
                    theme
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default(),
                ))
            })
            .collect();
        let mut locales = vec!["en", store.language()];
        if palette::has_cjk(query) {
            locales.extend(["zh", "zh-Hant"]);
        }
        let mut themes: Vec<(ThemeName, String)> = palettes::built_in()
            .iter()
            .map(|theme| {
                let name = ThemeName {
                    id: &theme.id,
                    names: locales
                        .iter()
                        .map(|locale| i18n::lookup(locale, &theme.name_key))
                        .collect(),
                    paper: theme.category == "paper",
                };
                (name, store.tr(&theme.name_key).to_owned())
            })
            .collect();
        themes.extend(custom.iter().map(|&(id, name)| {
            let theme = ThemeName {
                id,
                names: vec![name],
                paper: false,
            };
            (theme, name.to_owned())
        }));
        let names: Vec<ThemeName> = themes.iter().map(|(name, _)| name.clone()).collect();
        let chosen = store.ui.theme_id.as_str();
        let active = if themes.iter().any(|(t, _)| t.id == chosen) {
            chosen
        } else {
            palettes::default_id()
        };
        let current = store.tr("palette.current");
        palette::match_themes(query, &names)
            .into_iter()
            .map(|at| {
                let (theme, title) = &themes[at];
                let (mode, tokens) =
                    palettes::resolve(theme.id, &store.ui.custom_themes, model.mode());
                let swatch = palettes::Palette::new(&tokens, mode);
                let color = |role: &str| -> Hsla {
                    let c = swatch.get(role);
                    Rgba {
                        r: c.r,
                        g: c.g,
                        b: c.b,
                        a: c.a,
                    }
                    .into()
                };
                let (id, entity) = (theme.id.to_owned(), self.model.clone());
                Entry {
                    key: format!("theme:{id}"),
                    mark: Mark::Theme(color("background"), color("sidebar"), color("primary")),
                    title: title.clone(),
                    context: None,
                    snippet: None,
                    meta: (theme.id == active).then(|| current.to_owned()),
                    run: Some(Rc::new(move |_, cx| {
                        let id = id.clone();
                        entity.update(cx, |model, cx| {
                            model.act(cx, |store| store.save_pref("themeId", id.into(), false))
                        });
                    })),
                }
            })
            .collect()
    }

    fn action_entry(&self, action: Action, cx: &App) -> Option<Entry> {
        let model = self.model.read(cx);
        let store = &model.store;
        let entity = self.model.clone();
        let thread = store.route.thread().map(str::to_owned);
        let cwd = thread.as_ref().and_then(|id| {
            store
                .threads
                .get(id)
                .or_else(|| store.open.get(id).map(|o| &o.summary))
                .and_then(|t| t.cwd.clone())
        });
        let dark = theme::is_dark(cx);
        let tr = |key: &str| store.tr(key).to_owned();
        let with_store = |act: Box<dyn Fn(&mut verre_client::store::Store)>| -> Run {
            let entity = entity.clone();
            Rc::new(move |_, cx| {
                entity.update(cx, |model, cx| model.act(cx, |store| act(store)));
            })
        };
        let open = |target: OpenTarget| -> Option<Run> {
            let cwd = cwd.clone()?;
            Some(with_store(Box::new(move |store| {
                store.open_external(&cwd, target)
            })))
        };
        let (icon, title, run): (&'static str, String, Run) = match &action {
            Action::NewThread => (
                "square-pen",
                tr("sidebar.newThread"),
                with_store(Box::new(|store| {
                    store.navigate(
                        Route::New {
                            project: None,
                            agent: None,
                        },
                        false,
                    )
                })),
            ),
            Action::ToggleSidebar => {
                let entity = entity.clone();
                (
                    "panel-left",
                    tr("sidebar.toggle"),
                    Rc::new(move |_, cx| app::toggle_sidebar(&entity, cx)),
                )
            }
            Action::SwitchHost(host) => {
                let (icon, name) = match host {
                    Some(id) => ("server", store.host_name(id)?.to_owned()),
                    None => ("monitor", tr("host.thisComputer")),
                };
                let host = host.clone();
                (
                    icon,
                    store.trv("host.switchTo", &[("host", &name)]),
                    with_store(Box::new(move |store| store.switch_host(host.clone(), None))),
                )
            }
            Action::NavBack => (
                "arrow-left",
                tr("keys.navBack"),
                with_store(Box::new(|store| {
                    store.go_back();
                })),
            ),
            Action::NavForward => (
                "arrow-right",
                tr("keys.navForward"),
                with_store(Box::new(|store| {
                    store.go_forward();
                })),
            ),
            Action::Changes => (
                "file-diff",
                tr("changes.title"),
                with_store(Box::new(|store| store.toggle_drawer(RightDrawer::Changes))),
            ),
            Action::RawLog => (
                "scroll-text",
                tr("thread.rawLog"),
                with_store(Box::new(|store| store.toggle_drawer(RightDrawer::Raw))),
            ),
            Action::Pin(pinned) => {
                let (id, pinned) = (thread.clone()?, *pinned);
                (
                    if pinned { "pin-off" } else { "pin" },
                    tr(if pinned { "thread.unpin" } else { "thread.pin" }),
                    with_store(Box::new(move |store| {
                        store.update_thread(
                            &id,
                            serde_json::json!({ "pinned": !pinned }),
                            |_, _| {},
                        )
                    })),
                )
            }
            Action::Archive(archived) => {
                let (id, entity) = (thread.clone()?, entity.clone());
                (
                    if *archived {
                        "archive-restore"
                    } else {
                        "archive"
                    },
                    tr(if *archived {
                        "thread.unarchive"
                    } else {
                        "thread.archive"
                    }),
                    Rc::new(move |_, cx| app::toggle_archive(&entity, &id, cx)),
                )
            }
            Action::CopyMarkdown => {
                let (id, entity) = (thread.clone()?, entity.clone());
                (
                    "copy",
                    tr("thread.copyMarkdown"),
                    Rc::new(move |_, cx| export::copy_markdown(entity.clone(), &id, cx)),
                )
            }
            Action::ExportMarkdown => {
                let (id, entity) = (thread.clone()?, entity.clone());
                (
                    "download",
                    tr("thread.exportMarkdown"),
                    Rc::new(move |window, cx| {
                        export::save_markdown(entity.clone(), &id, window, cx)
                    }),
                )
            }
            Action::OpenEditor => ("code", tr("open.editor"), open(OpenTarget::Editor)?),
            Action::OpenTerminal => (
                "square-terminal",
                tr("open.terminal"),
                open(OpenTarget::Terminal)?,
            ),
            Action::OpenFolder => ("folder-open", tr("open.folder"), open(OpenTarget::Folder)?),
            Action::Attach => {
                let id = thread.clone()?;
                (
                    "plug",
                    tr("thread.attach"),
                    with_store(Box::new(move |store| store.attach(&id))),
                )
            }
            Action::Detach => {
                let id = thread.clone()?;
                (
                    "unplug",
                    tr("thread.detach"),
                    with_store(Box::new(move |store| store.request_release(&id))),
                )
            }
            Action::Settings => (
                "settings",
                tr("sidebar.settings"),
                with_store(Box::new(|store| {
                    store.navigate(Route::Settings(SettingsSection::General), false)
                })),
            ),
            Action::ToggleTheme => (
                if dark { "sun" } else { "moon" },
                format!(
                    "{}: {}",
                    tr("settings.theme"),
                    tr(if dark {
                        "settings.themeLight"
                    } else {
                        "settings.themeDark"
                    })
                ),
                with_store(Box::new(move |store| {
                    let next = if dark { "light" } else { "dark" };
                    store.save_pref("theme", next.into(), false)
                })),
            ),
            Action::BrowseThemes => (
                "palette",
                tr("palette.browseThemes"),
                with_store(Box::new(|store| {
                    store.navigate(Route::Settings(SettingsSection::Appearance), false)
                })),
            ),
        };
        Some(Entry {
            key: format!("action:{title}"),
            mark: Mark::Icon(icon),
            title,
            context: None,
            snippet: None,
            meta: action
                .command()
                .map(|command| keys::label(model, command))
                .filter(|label| !label.is_empty()),
            run: Some(run),
        })
    }

    fn sections(&self, cx: &App) -> Vec<Section> {
        let query = self.query(cx);
        let store = &self.model.read(cx).store;
        if palette::commands_only(&query) {
            let q = palette::command_query(&query);
            let actions = palette::actions(store)
                .into_iter()
                .filter_map(|action| {
                    let keywords = action.keywords();
                    let entry = self.action_entry(action, cx)?;
                    palette::matches_action(&q, &entry.title, keywords).then_some(entry)
                })
                .collect();
            return vec![
                Section {
                    label: store.tr("palette.actions"),
                    entries: actions,
                },
                Section {
                    label: store.tr("palette.themes"),
                    entries: self.theme_entries(&q, cx),
                },
            ];
        }
        let search = query.trim();
        if !search.is_empty() {
            let term = palette::find_term(search);
            let result = self.current(cx).and_then(|result| result.as_ref().ok());
            let entries = |found: Vec<(&ThreadSummary, &SearchHit)>| -> Vec<Entry> {
                found
                    .into_iter()
                    .map(|(thread, hit)| {
                        let found = hit
                            .item_id
                            .clone()
                            .filter(|_| !term.is_empty())
                            .map(|item| (item, term.to_owned()));
                        let snippet = palette::snippet_parts(&hit.snippet);
                        self.thread_entry(thread, Some(snippet), found, cx)
                    })
                    .collect()
            };
            let (mut hits, mut tucked) = (Vec::new(), Vec::new());
            if let Some(result) = result {
                let mut listed = palette::visible_hits(store, &result.hits);
                listed.truncate(HITS as usize);
                hits = entries(listed);
                if self.revealed {
                    tucked = entries(palette::hidden_hits(store, &result.hits));
                } else if result.hidden > 0 {
                    hits.push(self.reveal_entry(result.hidden, cx));
                }
            }
            return vec![
                Section {
                    label: store.tr("palette.results"),
                    entries: hits,
                },
                Section {
                    label: store.tr("palette.hiddenProjects"),
                    entries: tucked,
                },
            ];
        }
        let recent = palette::recent(store)
            .into_iter()
            .map(|thread| self.thread_entry(thread, None, None, cx))
            .collect();
        let actions = palette::actions(store)
            .into_iter()
            .filter_map(|action| self.action_entry(action, cx))
            .collect();
        vec![
            Section {
                label: store.tr("palette.recent"),
                entries: recent,
            },
            Section {
                label: store.tr("palette.actions"),
                entries: actions,
            },
        ]
    }

    // --- keys -----------------------------------------------------------------------------------

    fn entries(&self, cx: &App) -> Vec<Entry> {
        self.sections(cx)
            .into_iter()
            .flat_map(|section| section.entries)
            .collect()
    }

    fn move_active(&mut self, delta: isize, cx: &mut Context<Self>) {
        let sections = self.sections(cx);
        let total: usize = sections.iter().map(|s| s.entries.len()).sum();
        if total == 0 {
            return;
        }
        let selected = self.active.min(total - 1) as isize;
        self.active = (selected + delta).rem_euclid(total as isize) as usize;
        // The scrolled children are each section's label followed by its entries.
        let mut before = 0;
        let mut child = 0;
        for section in &sections {
            let count = section.entries.len();
            if count == 0 {
                continue;
            }
            if self.active < before + count {
                child += 1 + self.active - before;
                break;
            }
            before += count;
            child += 1 + count;
        }
        // The first entry shows its section's label too.
        self.scroll
            .scroll_to_item(if self.active == 0 { 0 } else { child });
        cx.notify();
    }

    fn run(&mut self, run: Option<Run>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = run else {
            self.reveal(cx);
            return;
        };
        self.close(window, cx);
        run(window, cx);
    }

    fn composing(&self, cx: &App) -> bool {
        self.input.read(cx).is_composing()
    }

    // --- view -----------------------------------------------------------------------------------

    fn mark(mark: &Mark, cx: &App) -> AnyElement {
        match mark {
            Mark::Agent(id) => widgets::agent_icon(id, 16., cx),
            Mark::Icon(name) => {
                widgets::icon(name, 16., theme::color(cx, "mutedForeground")).into_any_element()
            }
            Mark::Theme(background, side, accent) => div()
                .relative()
                .size(dp(16.))
                .rounded_full()
                .overflow_hidden()
                .border_1()
                .border_color(theme::color(cx, "foreground").opacity(0.15))
                .bg(*background)
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(dp(5.))
                        .rounded_l_full()
                        .bg(*side),
                )
                .child(
                    div()
                        .absolute()
                        .right(dp(2.))
                        .bottom(dp(2.))
                        .size(dp(6.))
                        .rounded_full()
                        .bg(*accent),
                )
                .into_any_element(),
        }
    }

    fn row(
        &self,
        index: usize,
        selected: bool,
        entry: Entry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme::color(cx, "mutedForeground");
        let run = entry.run.clone();
        let snippet = entry.snippet.map(|parts| {
            let mark = theme::color(cx, "warning").opacity(0.3);
            let foreground = theme::color(cx, "foreground");
            let mut text = String::new();
            let mut highlights = Vec::new();
            for (part, marked) in parts {
                let start = text.len();
                text.extend(part.chars().map(|c| if c == '\n' { ' ' } else { c }));
                if marked {
                    highlights.push((
                        start..text.len(),
                        HighlightStyle {
                            background_color: Some(mark),
                            color: Some(foreground),
                            ..Default::default()
                        },
                    ));
                }
            }
            div()
                .text_xs()
                .text_color(muted)
                .line_clamp(2)
                .text_ellipsis()
                .child(StyledText::new(text).with_highlights(highlights))
        });
        let spoken = match &entry.context {
            Some(context) => format!("{} · {context}", entry.title),
            None => entry.title.to_string(),
        };
        div()
            .id(ElementId::Name(format!("palette:{}", entry.key).into()))
            .role(Role::ListBoxOption)
            .aria_label(spoken)
            .aria_selected(selected)
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .gap(dp(12.))
            .px(dp(8.))
            .py(dp(8.))
            .rounded(dp(8.))
            .cursor_pointer()
            .when(selected, |d| d.bg(theme::color(cx, "accent")))
            .child(
                div()
                    .size(dp(20.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Self::mark(&entry.mark, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(dp(8.))
                            .min_w_0()
                            .child(div().min_w_0().truncate().text_sm().child(entry.title))
                            .when_some(entry.context, |d, context| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .max_w(relative(0.5))
                                        .truncate()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(context),
                                )
                            }),
                    )
                    .children(snippet),
            )
            .when_some(entry.meta, |d, meta| {
                d.child(div().flex_none().text_xs().text_color(muted).child(meta))
            })
            .when(selected, |d| {
                d.child(widgets::icon("corner-down-left", 14., muted))
            })
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.active != index {
                    this.active = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| this.run(run.clone(), window, cx)))
            .into_any_element()
    }
}

impl Render for PaletteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sections = self.sections(cx);
        let total: usize = sections.iter().map(|s| s.entries.len()).sum();
        let selected = if total == 0 {
            0
        } else {
            self.active.min(total - 1)
        };
        let muted = theme::color(cx, "mutedForeground");
        let border = theme::color(cx, "border");
        let key = self.search_key(cx);
        let searching = key.is_some() && self.current(cx).is_none();
        let empty = (total == 0).then(|| {
            let store = &self.model.read(cx).store;
            match self.current(cx) {
                Some(Err(error)) => error.clone(),
                _ => store
                    .tr(if searching {
                        "common.loading"
                    } else if palette::commands_only(&self.query(cx)) {
                        "palette.noActions"
                    } else {
                        "palette.empty"
                    })
                    .to_owned(),
            }
        });
        let mut list = div()
            .id("palette-list")
            .role(Role::ListBox)
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .p(dp(8.));
        let mut index = 0;
        for section in sections {
            if section.entries.is_empty() {
                continue;
            }
            list = list.child(
                div()
                    .flex_none()
                    .px(dp(8.))
                    .pt(dp(6.))
                    .pb(dp(4.))
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(section.label),
            );
            for entry in section.entries {
                list = list.child(self.row(index, index == selected, entry, cx));
                index += 1;
            }
        }
        if let Some(text) = empty {
            list = list.child(
                div()
                    .px(dp(12.))
                    .py(dp(32.))
                    .text_center()
                    .text_sm()
                    .text_color(muted)
                    .child(text),
            );
        }
        let zoom = window.rem_size() / px(16.);
        let max = (px(544. * zoom)).min(window.viewport_size().height * 0.76);
        div()
            .flex()
            .flex_col()
            .max_h(max)
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                if !this.composing(cx) {
                    this.move_active(-1, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                if !this.composing(cx) {
                    this.move_active(1, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Enter, window, cx| {
                // The dialog would take Enter as confirming and close.
                cx.stop_propagation();
                if this.composing(cx) {
                    return;
                }
                let mut entries = this.entries(cx);
                if !entries.is_empty() {
                    let at = this.active.min(entries.len() - 1);
                    let run = entries.swap_remove(at).run;
                    this.run(run, window, cx);
                }
            }))
            .child(
                div()
                    .flex_none()
                    .h(dp(48.))
                    .flex()
                    .items_center()
                    .gap(dp(10.))
                    .px(dp(16.))
                    .border_b_1()
                    .border_color(border)
                    .child(if searching {
                        widgets::spinner().color(muted).into_any_element()
                    } else {
                        widgets::icon("search", 16., muted).into_any_element()
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.input).appearance(false)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(dp(6.))
                            .rounded(dp(4.))
                            .border_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted)
                            .child("Esc"),
                    ),
            )
            .child(list)
    }
}
