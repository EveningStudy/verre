//! The sidebar: search, new thread, and the thread rows `verre_client::sidebar` composes.

use std::time::Duration;

use chrono::Datelike as _;
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    popover::Popover,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use verre_client::{
    format::{RelativeTime, relative_time},
    keyboard::Command,
    prefs::{SidebarScope, THREAD_SOURCES, source_name},
    sidebar::{self, Frozen, Group, Heading, Hint, Note, Row, ViewState},
    store::{Route, SettingsSection},
    thread_state::{self, Attention},
};
use verre_proto::ThreadSummary;

use super::widgets::dp;
use super::{actions as app_actions, dialogs, hosts, keys, motion, usage, widgets};
use crate::{
    model::{Model, now_ms},
    theme,
};

/// How long the pointer rests before the rows move again.
const AIM: Duration = Duration::from_millis(1500);

pub struct SidebarView {
    model: Entity<Model>,
    view: ViewState,
    rows: Vec<Row>,
    /// Element id of each row, so a thread listed twice does not repeat ids.
    keys: Vec<SharedString>,
    list: ListState,
    revision: u64,
    _observe: Subscription,
    _tick: Task<()>,
    footer: Option<Footer>,
    /// The thread row under the pointer: its controls take room only while it is there.
    hovered: Option<SharedString>,
    /// Lets the frozen rows go once the pointer rests.
    aiming: Option<Task<()>>,
}

type Footer = (
    bool,
    bool,
    bool,
    bool,
    verre_client::store::Status,
    Option<(bool, String)>,
);

/// The footer's update pill: whether it is installing, and its label. A paired device never has
/// one.
fn update_pill(store: &verre_client::store::Store) -> Option<(bool, String)> {
    if store.device.as_ref().is_some_and(|d| d.remote_client) {
        return None;
    }
    let update = store.offered_update()?;
    let label = if update.installing {
        store.tr("update.sidebarUpdating").to_owned()
    } else {
        let version = format!("v{}", update.new_version()?);
        store.trv("update.sidebarPill", &[("version", &version)])
    };
    Some((update.installing, label))
}

/// A localised label for how long ago something happened. Empty when the agent gave no time.
pub fn ago(model: &Model, ts: i64) -> String {
    if ts == 0 {
        return String::new();
    }
    let store = &model.store;
    let count = |key: &str, n: u64| store.trv(key, &[("n", &n.to_string())]);
    match relative_time(ts, now_ms()) {
        RelativeTime::Now => store.tr("time.now").to_owned(),
        RelativeTime::Minutes(n) => count("time.minutes", n),
        RelativeTime::Hours(n) => count("time.hours", n),
        RelativeTime::Days(n) => count("time.days", n),
        RelativeTime::Weeks(n) => count("time.weeks", n),
        RelativeTime::Date => chrono::DateTime::from_timestamp_millis(ts)
            .map(|date| {
                let date = date.with_timezone(&chrono::Local);
                let this_year = date.year() == chrono::Local::now().year();
                let format = if this_year { "%m/%d" } else { "%Y/%m" };
                date.format(format).to_string()
            })
            .unwrap_or_default(),
    }
}

impl SidebarView {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |this, _, cx| this.refresh(cx));
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            model,
            view: ViewState::default(),
            rows: Vec::new(),
            keys: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            revision: u64::MAX,
            _observe: observe,
            _tick: tick,
            footer: None,
            hovered: None,
            aiming: None,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let store = &self.model.read(cx).store;
        let revision = store.lists_revision;
        // What the rows' revision does not cover: the footer and the current page.
        let narrow = self.model.read(cx).narrow;
        let footer = (
            narrow,
            store.agents.iter().any(|a| !a.rate_limits.is_empty()),
            matches!(store.route, Route::New { .. }),
            matches!(store.route, Route::Settings(_)),
            store.connection,
            update_pill(store),
        );
        if self.footer.as_ref() != Some(&footer) {
            self.footer = Some(footer);
            cx.notify();
        }
        if revision == self.revision {
            return;
        }
        self.revision = revision;
        self.rebuild(cx);
    }

    /// The pointer moves over the list: nothing under it changes places until it rests.
    fn aim(&mut self, cx: &mut Context<Self>) {
        if self.view.frozen.is_none() {
            let store = &self.model.read(cx).store;
            self.view.frozen = Some(Frozen::new(store, &self.rows));
        }
        self.aiming = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AIM).await;
            let _ = this.update(cx, |this, cx| this.thaw(cx));
        }));
    }

    fn thaw(&mut self, cx: &mut Context<Self>) {
        self.aiming = None;
        if self.view.frozen.take().is_some() {
            self.rebuild(cx);
        }
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let store = &self.model.read(cx).store;
        self.view.follow(store.route.thread());
        let rows = sidebar::rows(store, &self.view, now_ms());
        // Only the changed middle is remeasured, so the scroll position holds.
        let prefix = self
            .rows
            .iter()
            .zip(&rows)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = self.rows[prefix..]
            .iter()
            .rev()
            .zip(rows[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let old = self.rows.len() - suffix;
        let new = rows.len() - suffix;
        self.list.splice(prefix..old, new - prefix);
        self.keys = sidebar::row_keys(&rows)
            .into_iter()
            .map(Into::into)
            .collect();
        self.rows = rows;
        cx.notify();
    }

    fn summary<'a>(&self, id: &str, model: &'a Model) -> Option<&'a ThreadSummary> {
        model
            .store
            .threads
            .get(id)
            .or_else(|| model.store.open.get(id).map(|open| &open.summary))
    }

    fn row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (Some(row), Some(key)) = (self.rows.get(at).cloned(), self.keys.get(at).cloned())
        else {
            return div().into_any_element();
        };
        let in_project = is_in_project(&row);
        let first = in_project && (at == 0 || !is_in_project(&self.rows[at - 1]));
        let last = in_project
            && self
                .rows
                .get(at + 1)
                .is_none_or(|next| !is_in_project(next));
        let element = match row {
            Row::Heading { heading, count } => self.heading(heading, count, cx),
            Row::Project { .. } => self.project(row, window, cx),
            Row::Thread {
                id,
                in_project,
                context,
                branch,
                children_open,
                parent,
                slot,
                echo,
                in_pinned,
            } => {
                let place = Place {
                    in_project,
                    context,
                    branch,
                    slot,
                    echo,
                    in_pinned,
                };
                self.thread_row(&id, key.clone(), place, children_open, parent, cx)
            }
            Row::Hint(hint) => self.hint(hint, cx),
            Row::More {
                path,
                hidden,
                remote,
                expanded,
                flat,
            } => self.more(path, hidden, remote, expanded, flat, cx),
            Row::Section { group, count, open } => self.section(group, count, open, cx),
            Row::Automated { group, count, open } => self.automated(group, count, open, cx),
            Row::Note {
                note,
                in_project,
                nested,
            } => self.note(note, in_project, nested, cx),
            Row::LoadAll => self.load_all(cx),
        };
        let element = if in_project {
            in_project_row(element, first, last, cx)
        } else {
            element
        };
        div()
            .id(ElementId::Name(key))
            .w_full()
            .px(dp(8.))
            .child(element)
            .into_any_element()
    }

    fn heading(&mut self, heading: Heading, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.read(cx);
        let store = &model.store;
        let label = match heading {
            Heading::Active => store.tr("sidebar.active"),
            Heading::Pinned => store.tr("thread.pinned"),
            Heading::Quick => store.tr("sidebar.quickChats"),
            Heading::Projects => store.tr("sidebar.projects"),
        };
        let muted = theme::color(cx, "sidebarMutedForeground");
        let show_count = count > 0 && heading != Heading::Projects;
        let quick_label = store.trv(
            "sidebar.newThreadIn",
            &[("name", store.tr("sidebar.quickChats"))],
        );
        let count_text = || {
            div()
                .text_size(dp(11.))
                .text_color(muted.opacity(0.72))
                .child(count.to_string())
        };
        // The buttons hang into the row's padding so their icons share the sidebar's right axis.
        let actions = || div().flex().items_center().mr(dp(-8.)).mb(dp(-2.));
        div()
            .h(dp(32.))
            .flex()
            .items_end()
            .gap(dp(8.))
            .px(dp(10.))
            .pb(dp(4.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted.opacity(0.85))
            .child(div().flex_1().truncate().child(label))
            .when(show_count && heading != Heading::Quick, |d| {
                d.child(count_text())
            })
            .when(heading == Heading::Quick, |d| {
                let model = self.model.clone();
                let button = widgets::icon_button_xs("quick-new", "square-pen", quick_label, cx)
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| {
                                store.navigate(
                                    Route::New {
                                        project: None,
                                        agent: None,
                                    },
                                    false,
                                )
                            })
                        });
                    });
                d.child(
                    actions()
                        .gap(dp(4.))
                        .when(show_count, |d| d.child(count_text()))
                        .child(button),
                )
            })
            .when(heading == Heading::Projects, |d| {
                d.child(
                    actions()
                        .gap(dp(2.))
                        .child(self.filter_menu(cx))
                        .child(self.add_project_button(cx)),
                )
            })
            .into_any_element()
    }
    fn add_project_button(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = self.model.read(cx).store.tr("sidebar.addProject");
        let model = self.model.clone();
        widgets::icon_button_xs("add-project", "folder-plus", label, cx)
            .on_click(move |_, window, cx| dialogs::add_project(model.clone(), window, cx))
    }

    fn filter_menu(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        let store = &model.read(cx).store;
        let active =
            store.filters != Default::default() || store.ui.sidebar_scope != SidebarScope::All;
        let label = store.tr("sidebar.filter");
        Popover::new("sidebar-filter")
            .anchor(Anchor::TopLeft)
            .p_0()
            .trigger(
                widgets::icon_button_xs("filter", "list-filter", label, cx)
                    .when(active, |b| b.text_color(theme::color(cx, "primary")))
                    .on_click(|_, _, _| {}),
            )
            .content(move |_, _, cx| filter_panel(&model, cx))
    }
    fn project(&mut self, row: Row, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Row::Project {
            path,
            name,
            suffix,
            exists,
            pinned,
            hidden,
            count,
            archivable,
            nothing_to_archive,
            collapsed,
            attention,
        } = row
        else {
            return div().into_any_element();
        };
        let store = &self.model.read(cx).store;
        let real = !path.is_empty();
        let name = name.unwrap_or_else(|| store.tr("sidebar.other").to_owned());
        let foreground = theme::color(cx, "sidebarForeground");
        let muted = theme::color(cx, "sidebarMutedForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let dot = attention.map(|dot| match dot {
            sidebar::Dot::Input => theme::color(cx, "warning"),
            sidebar::Dot::Error => theme::color(cx, "error"),
            sidebar::Dot::Running => theme::color(cx, "info"),
        });
        let icon = if exists && real {
            widgets::monogram(&name, suffix.as_deref(), cx)
                .when(hidden, |d| d.opacity(0.55))
                .into_any_element()
        } else {
            widgets::icon(if exists { "folder" } else { "folder-x" }, 16., muted).into_any_element()
        };
        let group = SharedString::from(format!("project-{path}"));
        let toggle_path = path.clone();
        let spoken = match &suffix {
            Some(suffix) => format!("{name} {suffix}"),
            None => name.clone(),
        };
        let expand = {
            let (model, path) = (self.model.clone(), path.clone());
            move |cx: &mut App| {
                model.update(cx, |model, cx| {
                    model.act(cx, |store| store.set_project_expanded(&path, collapsed))
                });
            }
        };
        let header = div()
            .id(ElementId::Name(format!("project:{path}").into()))
            .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
            .group(group.clone())
            .h(dp(32.))
            .w_full()
            .flex()
            .items_center()
            .gap(dp(10.))
            .pl(dp(10.))
            .pr(dp(8.))
            .rounded(dp(8.))
            .cursor_pointer()
            .hover(|s| s.bg(hover))
            .child(icon)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(dp(6.))
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if !exists || hidden {
                        muted
                    } else {
                        foreground.opacity(0.92)
                    })
                    .child(div().min_w_0().truncate().child(name.clone()))
                    .when_some(suffix, |d, suffix| {
                        d.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(muted.opacity(0.72))
                                .child(suffix),
                        )
                    }),
            )
            .when(pinned, |d| {
                d.child(widgets::icon("pin", 12., muted.opacity(0.7)))
            })
            .when_some(dot, |d, dot| {
                d.child(div().size(dp(6.)).rounded_full().bg(dot))
            })
            .when(collapsed && count > 0, |d| {
                d.child(
                    div()
                        .text_size(dp(11.))
                        .text_color(muted.opacity(0.72))
                        .child(count.to_string()),
                )
            })
            .child(widgets::icon(
                if collapsed {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                12.,
                muted.opacity(0.75),
            ))
            .when(real && exists, |d| {
                let model = self.model.clone();
                let path = path.clone();
                let label = store.trv("sidebar.newThreadIn", &[("name", &name)]);
                d.child(
                    div()
                        .absolute()
                        .right(dp(28.))
                        .invisible()
                        .group_hover(group.clone(), |s| s.visible())
                        .bg(hover)
                        .rounded(dp(6.))
                        .child(
                            widgets::icon_button_xs(
                                ElementId::Name(format!("new-in:{path}").into()),
                                "square-pen",
                                label,
                                cx,
                            )
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let path = path.clone();
                                model.update(cx, |model, cx| {
                                    model.act(cx, |store| {
                                        store.navigate(
                                            Route::New {
                                                project: Some(path),
                                                agent: None,
                                            },
                                            false,
                                        )
                                    })
                                });
                            }),
                        ),
                )
            })
            .relative()
            .on_click(cx.listener(move |this, _, _, cx| {
                let path = toggle_path.clone();
                this.model.update(cx, |model, cx| {
                    model.act(cx, |store| store.set_project_expanded(&path, collapsed))
                });
            }));
        let header = widgets::disclosure(header, !collapsed, expand)
            .aria_label(spoken)
            .tab_index(0);
        let wrapper = div().pt(dp(8.));
        if !real {
            return wrapper.child(header).into_any_element();
        }
        let model = self.model.clone();
        wrapper
            .child(header.context_menu(move |menu, _, cx| {
                let archive = (!nothing_to_archive).then_some(archivable);
                project_items(menu, model.clone(), &path, archive, cx)
            }))
            .into_any_element()
    }

    fn hint(&mut self, hint: Hint, cx: &mut Context<Self>) -> AnyElement {
        let store = &self.model.read(cx).store;
        let (text, action) = match hint {
            Hint::Hidden => ("sidebar.hiddenEmpty", "sidebar.showHidden"),
            Hint::Disabled => ("sidebar.disabledEmpty", "sidebar.showDisabled"),
        };
        let (text, action) = (store.tr(text), store.tr(action));
        let model = self.model.clone();
        div()
            .h(dp(56.))
            .flex()
            .flex_col()
            .justify_center()
            .items_start()
            .pl(dp(12.))
            .pr(dp(8.))
            .text_xs()
            .text_color(theme::color(cx, "sidebarMutedForeground"))
            .child(div().line_clamp(2).text_ellipsis().child(text))
            .child(
                div()
                    .id(ElementId::Name(format!("hint:{hint:?}").into()))
                    .role(Role::Button)
                    .aria_label(action)
                    .tab_index(0)
                    .cursor_pointer()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::color(cx, "primary"))
                    .hover(|s| s.underline())
                    .child(action)
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| match hint {
                                Hint::Hidden => {
                                    let mut filters = store.filters.clone();
                                    filters.show_hidden = true;
                                    store.set_filters(filters);
                                }
                                Hint::Disabled => {
                                    store.save_pref("hideDisabledAgentHistory", false.into(), false)
                                }
                            })
                        });
                    }),
            )
            .into_any_element()
    }

    fn thread_row(
        &mut self,
        id: &str,
        key: SharedString,
        place: Place,
        children_open: bool,
        parent: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = self.model.read(cx);
        let Some(thread) = self.summary(id, model) else {
            return div().h(dp(37.)).into_any_element();
        };
        let store = &model.store;
        let Place {
            in_project,
            context,
            branch,
            slot,
            echo,
            in_pinned,
        } = place;
        let active = store.route.thread() == Some(id) && !echo;
        // The thread of the other pane, as dim as a row under the pointer.
        let beside = !active && !echo && store.on_screen(id);
        let busy = thread_state::needs_attention(thread);
        let unread = store.unread.contains_key(id);
        let attaching = store.attaching.contains(id);
        let strong = active || busy || unread;
        let foreground = theme::color(cx, "sidebarForeground");
        let muted = theme::color(cx, "sidebarMutedForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let selected = theme::color(cx, "sidebarRowActive");
        // The word gives way to the context label.
        let worded = context.is_none();
        let status = thread_state::attention(thread).map(|attention| match attention {
            Attention::Running => ("status.running", "loader-circle", "infoForeground"),
            Attention::Input => (
                "status.awaiting_input",
                "message-circle-question-mark",
                "warningForeground",
            ),
            Attention::Error => ("status.error", "circle-alert", "errorForeground"),
        });
        let padding = match (in_project, parent.is_some()) {
            (true, true) => 16.,
            (true, false) => 8.,
            (false, true) => 16.,
            (false, false) => 10.,
        };
        let right_pad = 8.;
        let group = SharedString::from(format!("row-{id}"));
        let archived = thread.archived;
        let children = thread.child_count;
        let time = ago(model, thread.updated_at);
        let archive_label = store.tr(if archived {
            "thread.unarchive"
        } else {
            "thread.archive"
        });
        let title = thread.label().to_owned();
        let forked = thread.forked_from.as_ref().map(|fork| {
            let source = store
                .threads
                .get(&fork.thread_id)
                .map_or(fork.title.as_str(), |source| source.label());
            store.trv("thread.forkedFrom", &[("title", source)])
        });
        let folder = (!in_project || branch.is_some())
            .then(|| thread.cwd.clone())
            .flatten()
            .filter(|cwd| !cwd.is_empty());
        let when = (thread.updated_at > 0).then(|| {
            let chinese = store.language().starts_with("zh");
            super::turn_footer::start_time(thread.updated_at, chinese)
        });
        let tooltip = [
            Some(title.clone()),
            forked.clone(),
            branch.clone(),
            folder,
            when,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let spoken_title = match status {
            Some((word, ..)) => format!("{title}, {}", store.tr(word)),
            None => title.clone(),
        };
        let agent = thread.agent_id.clone();
        let pinned = thread.pinned;
        let id_owned = id.to_owned();
        let parent_owned = parent.clone();

        // A pinned thread is listed twice, so the pointer is over a list row, not a thread.
        let hovered = self.hovered.as_ref() == Some(&key);
        let mut row = div()
            .id(ElementId::Name(
                format!("thread:{id}:{}", parent.as_deref().unwrap_or("")).into(),
            ))
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                if *over {
                    this.hovered = Some(key.clone());
                } else if this.hovered.as_ref() == Some(&key) {
                    this.hovered = None;
                }
                cx.notify();
            }))
            .tab_index(0)
            .role(Role::ListItem)
            .aria_label(spoken_title)
            .aria_selected(active)
            .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
            .group(group.clone())
            .relative()
            .h(dp(34.))
            .w_full()
            .flex()
            .items_center()
            .gap(dp(if in_project || parent.is_some() {
                8.
            } else {
                10.
            }))
            .pl(dp(padding))
            .pr(dp(right_pad))
            .rounded(dp(7.))
            .overflow_hidden()
            .cursor_pointer();
        row = if active {
            // In light themes a crisp hairline ring and whisper shadow lift the active card;
            // in dark themes a faint inset rim gives the same quiet definition.
            let dark = theme::is_dark(cx);
            let ring = if dark {
                theme::color(cx, "sidebarForeground").opacity(0.06)
            } else {
                theme::color(cx, "sidebarBorder").opacity(0.85)
            };
            let mut shadows = vec![BoxShadow {
                color: ring,
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(1.),
                inset: true,
            }];
            if !dark {
                shadows.push(BoxShadow {
                    color: hsla(0., 0., 0., 0.04),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(2.),
                    spread_radius: px(0.),
                    inset: false,
                });
            }
            row.bg(selected).shadow(shadows)
        } else {
            row.hover(|s| s.bg(hover)).when(beside, |d| d.bg(hover))
        };
        row = row
            .when(parent.is_some(), |d| {
                d.child(widgets::icon("corner-down-right", 12., muted.opacity(0.6)))
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .when(!strong, |d| {
                        d.opacity(0.75)
                            .group_hover(group.clone(), |s| s.opacity(1.))
                    })
                    .child(widgets::agent_icon(&agent, 16., cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(if strong {
                        foreground
                    } else {
                        foreground.opacity(0.8)
                    })
                    .when(strong, |d| d.font_weight(FontWeight::MEDIUM))
                    .when(archived, |d| d.italic())
                    .child(title),
            )
            .when_some(context, |d, context| {
                d.child(
                    div()
                        .max_w(relative(0.35))
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(context),
                )
            })
            // What tells the row apart is in its title; the marks say what it is and the tooltip
            // names them.
            .when(forked.is_some(), |d| {
                d.child(widgets::icon("git-fork", 12., muted.opacity(0.8)))
            })
            .when(branch.is_some(), |d| {
                d.child(widgets::icon("git-branch", 12., muted.opacity(0.8)))
            })
            // Under the Pinned heading the pin mark would only repeat it.
            .when(pinned && !in_pinned, |d| {
                d.child(widgets::icon("pin", 12., muted.opacity(0.8)))
            });
        // Whoever shows automated sessions is looking for these too.
        let shown = children_open || hovered || store.filters.show_internal;
        if children > 0 && parent.is_none() && shown {
            let toggle = id_owned.clone();
            row = row.child(
                div()
                    .id(ElementId::Name(format!("children:{id}").into()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(dp(2.))
                    .px(dp(4.))
                    .h(dp(20.))
                    .rounded(dp(4.))
                    .text_size(rems(11. / 16.))
                    .text_color(muted)
                    .hover(|s| s.bg(selected))
                    .child(widgets::icon(
                        if children_open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        12.,
                        muted,
                    ))
                    .child(children.to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_children(&toggle, cx);
                    })),
            );
        }
        let trailing = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_end()
            .gap(dp(6.))
            .h(dp(24.))
            .text_size(dp(11.))
            .text_color(muted.opacity(0.72));
        let trailing = if attaching {
            trailing.child(widgets::spinner().small().color(muted))
        } else if let Some((label, icon, role)) = status {
            let color = theme::color(cx, role);
            let mark = if label == "status.running" {
                widgets::spinner().small().color(color).into_any_element()
            } else {
                widgets::icon(icon, 14., color).into_any_element()
            };
            let width = if model.narrow {
                0.
            } else {
                store.ui.sidebar_width - 16.
            };
            trailing.child(widgets::with_tooltip(
                div()
                    .id(ElementId::Name(format!("status:{id}").into()))
                    .flex()
                    .items_center()
                    .gap(dp(4.))
                    .when(worded && width >= 320., |d| {
                        d.text_color(color).child(store.tr(label).to_owned())
                    })
                    .child(mark),
                store.tr(label),
            ))
        } else {
            let model_entity = self.model.clone();
            let archive_id = id_owned.clone();
            // As on the web, the archive button takes the time's place while the row is hovered.
            let offer = hovered && parent.is_none();
            trailing
                .when(offer, |d| {
                    d.child(
                        widgets::icon_button_xs(
                            ElementId::Name(format!("archive:{id}").into()),
                            if archived {
                                "archive-restore"
                            } else {
                                "archive"
                            },
                            archive_label,
                            cx,
                        )
                        .size(dp(20.))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            app_actions::toggle_archive(&model_entity, &archive_id, cx);
                        }),
                    )
                })
                .when(unread, |d| {
                    d.child(
                        div()
                            .size(dp(6.))
                            .rounded_full()
                            .bg(theme::color(cx, "info")),
                    )
                })
                .when(!offer, |d| d.child(time))
        };
        row = row.child(trailing);
        let click_id = id_owned.clone();
        row = row.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
            let id = click_id.clone();
            let parent = parent_owned.clone();
            if event.modifiers().secondary(cx) {
                this.model.update(cx, |model, cx| {
                    model.act(cx, |store| store.open_beside(&id))
                });
                return;
            }
            if let Some(slot) = slot {
                this.view.held = Some((id.clone(), slot));
            }
            this.model.update(cx, |model, cx| {
                model.act(cx, |store| match parent {
                    None => store.navigate(Route::Thread(id), false),
                    Some(parent) => {
                        store.navigate(Route::Thread(parent.clone()), false);
                        store.open_drawer(verre_client::store::RightDrawer::Child {
                            thread: id,
                            from_parent: Some(parent),
                        });
                    }
                })
            });
        }));
        let row = widgets::with_tooltip(row, tooltip);
        let model = self.model.clone();
        let menu_id = id_owned;
        let item = row.context_menu(move |menu, window, cx| {
            app_actions::thread_menu(menu, model.clone(), &menu_id, window, cx)
        });
        div().w_full().py(dp(1.)).child(item).into_any_element()
    }

    fn toggle_children(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.view.children_open.remove(id) {
            self.view.children_open.insert(id.to_owned());
            let id = id.to_owned();
            self.model.update(cx, |model, cx| {
                model.act(cx, |store| store.load_children(&id))
            });
        }
        self.rebuild(cx);
    }

    fn more(
        &mut self,
        path: String,
        hidden: usize,
        remote: usize,
        expanded: bool,
        flat: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = &self.model.read(cx).store;
        let label = if hidden > 0 {
            store.trv("sidebar.showMore", &[("n", &hidden.to_string())])
        } else if remote > 0 {
            store.trv("sidebar.loadMore", &[("n", &remote.to_string())])
        } else {
            store.tr("sidebar.showLess").to_owned()
        };
        let loading = store.loading_more;
        let muted = theme::color(cx, "sidebarMutedForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let load = hidden == 0 && remote > 0;
        let button = div()
            .id(ElementId::Name(format!("more:{path}").into()))
            .tab_index(0)
            .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
            .h(dp(28.))
            .w_full()
            .flex()
            .items_center()
            .gap(dp(6.))
            .px(dp(if flat { 10. } else { 8. }))
            .rounded(dp(6.))
            .text_xs()
            .text_color(muted.opacity(0.85))
            .cursor_pointer()
            .hover(|s| {
                s.bg(hover)
                    .text_color(theme::color(cx, "sidebarForeground"))
            })
            .when(load && loading, |d| d.child(widgets::spinner().xsmall()))
            .role(Role::Button)
            .aria_label(label.clone())
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                if load {
                    let path = path.clone();
                    this.model.update(cx, |model, cx| {
                        model.act(cx, |store| store.load_project_threads(&path))
                    });
                    this.view.expanded_more.insert(path.clone());
                    return;
                }
                if expanded && hidden == 0 {
                    this.view.expanded_more.remove(&path);
                } else {
                    this.view.expanded_more.insert(path.clone());
                }
                this.rebuild(cx);
            }));
        div().w_full().py(dp(0.5)).child(button).into_any_element()
    }

    fn group_row(
        &mut self,
        key: String,
        label: String,
        open: bool,
        height: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme::color(cx, "sidebarMutedForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let spoken = label.clone();
        let toggle = {
            let (model, key) = (self.model.clone(), key.clone());
            move |cx: &mut App| {
                model.update(cx, |model, cx| {
                    model.act(cx, |store| store.set_sidebar_group_open(&key, !open))
                });
            }
        };
        div()
            .h(dp(height))
            .flex()
            .items_end()
            .child(
                widgets::disclosure(
                    div().id(ElementId::Name(format!("group:{key}").into())),
                    open,
                    toggle,
                )
                .aria_label(spoken)
                .tab_index(0)
                .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
                .h(dp(32.))
                .w_full()
                .flex()
                .items_center()
                .gap(dp(10.))
                .pl(dp(10.))
                .pr(dp(8.))
                .rounded(dp(8.))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .cursor_pointer()
                .hover(|s| s.bg(hover))
                .child(
                    div()
                        .w(dp(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(widgets::icon(
                            if open {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            12.,
                            muted.opacity(0.75),
                        )),
                )
                .child(div().flex_1().truncate().child(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let key = key.clone();
                    this.model.update(cx, |model, cx| {
                        model.act(cx, |store| store.set_sidebar_group_open(&key, !open))
                    });
                })),
            )
            .into_any_element()
    }

    fn section(
        &mut self,
        group: Group,
        count: usize,
        open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = &self.model.read(cx).store;
        let n = count.to_string();
        let label = match group {
            Group::Older => store.trv("sidebar.olderProjects", &[("n", &n)]),
            Group::Missing => store.trv("sidebar.missingFolders", &[("n", &n)]),
            Group::Archived => format!("{} ({count})", store.tr("sidebar.archived")),
        };
        self.group_row(group.key().into(), label, open, 40., cx)
    }

    fn automated(
        &mut self,
        group: String,
        count: usize,
        open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = &self.model.read(cx).store;
        let label = store.trv("sidebar.automated", &[("n", &count.to_string())]);
        let muted = theme::color(cx, "sidebarMutedForeground");
        let foreground = theme::color(cx, "sidebarForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let spoken = label.clone();
        let toggle = {
            let (model, key) = (self.model.clone(), group.clone());
            move |cx: &mut App| {
                model.update(cx, |model, cx| {
                    model.act(cx, |store| store.set_sidebar_group_open(&key, !open))
                });
            }
        };
        let row = widgets::disclosure(
            div().id(ElementId::Name(format!("group:{group}").into())),
            open,
            toggle,
        )
        .aria_label(spoken)
        .tab_index(0)
        .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
        .h(dp(28.))
        .w_full()
        .flex()
        .items_center()
        .gap(dp(8.))
        .px(dp(8.))
        .rounded(dp(6.))
        .text_xs()
        .text_color(muted.opacity(0.85))
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(foreground))
        .child(
            div()
                .w(dp(16.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(widgets::icon(
                    if open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    12.,
                    muted.opacity(0.75),
                )),
        )
        .child(div().flex_1().truncate().child(label))
        .on_click(cx.listener(move |this, _, _, cx| {
            let key = group.clone();
            this.model.update(cx, |model, cx| {
                model.act(cx, |store| store.set_sidebar_group_open(&key, !open))
            });
        }));
        div().w_full().py(dp(1.)).child(row).into_any_element()
    }

    fn note(
        &mut self,
        note: Note,
        in_project: bool,
        nested: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = &self.model.read(cx).store;
        let text = store.tr(match note {
            Note::Loading => "common.loading",
            Note::NoChildren => "drawer.noChildren",
            Note::NoMatches => "sidebar.noMatches",
            Note::NoProjects => "sidebar.noProjects",
            Note::NoThreads => "sidebar.noThreads",
            Note::Missing => "sidebar.missing",
        });
        let content = div()
            .min_h(dp(28.))
            .w_full()
            .py(dp(4.))
            .pr(dp(8.))
            .flex()
            .items_center()
            .pl(dp(match (in_project, nested) {
                (true, true) => 24.,
                (true, false) => 8.,
                (false, true) => 40.,
                (false, false) => 10.,
            }))
            .text_xs()
            .text_color(theme::color(cx, "sidebarMutedForeground"))
            .child(div().flex_1().min_w_0().whitespace_normal().child(text));
        if in_project {
            div().w_full().py(dp(0.5)).child(content).into_any_element()
        } else {
            content.into_any_element()
        }
    }

    fn load_all(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let store = &self.model.read(cx).store;
        let label = store.tr("sidebar.loadOlder");
        let loading = store.loading_more;
        let model = self.model.clone();
        div()
            .h(dp(37.))
            .flex()
            .items_center()
            .justify_center()
            .child(
                Button::new("load-older")
                    .ghost()
                    .small()
                    .label(label)
                    .loading(loading)
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| store.load_more_threads())
                        });
                    }),
            )
            .into_any_element()
    }
}

/// Center of the 16px project monogram (10px row padding + 8px half-icon - 0.5px half-stroke).
const PROJECT_RAIL: f32 = 17.5;

/// Where rows inside an expanded project begin: 5.5px clear of the 1px vertical rail so active
/// pills keep symmetric 8px horizontal padding and sit cleanly aligned on a 4px grid.
const PROJECT_INSET: f32 = 24.;

/// Rows that belong visually inside an expanded project and share its vertical guide rail.
fn is_in_project(row: &Row) -> bool {
    match row {
        Row::Thread { in_project, .. } | Row::Note { in_project, .. } => *in_project,
        Row::More { flat, .. } => !*flat,
        Row::Automated { .. } => true,
        _ => false,
    }
}

/// Wraps a row belonging to an expanded project with a whisper-thin vertical guide rail aligned
/// under the project monogram's center and clean end caps on the first and last child rows.
fn in_project_row(child: AnyElement, first: bool, last: bool, cx: &App) -> AnyElement {
    let rail =
        theme::color(cx, "sidebarForeground").opacity(if theme::is_dark(cx) { 0.10 } else { 0.09 });
    div()
        .relative()
        .w_full()
        .flex()
        .pl(dp(PROJECT_INSET))
        .child(
            div()
                .absolute()
                .left(dp(PROJECT_RAIL))
                .top(if first { dp(3.) } else { dp(0.) })
                .bottom(if last { dp(4.) } else { dp(0.) })
                .w(px(1.))
                .when(first, |d| d.rounded_t_full())
                .when(last, |d| d.rounded_b_full())
                .bg(rail),
        )
        .child(div().flex_1().min_w_0().child(child))
        .into_any_element()
}

/// Where a thread row is listed.
struct Place {
    in_project: bool,
    context: Option<String>,
    branch: Option<String>,
    slot: Option<usize>,
    echo: bool,
    in_pinned: bool,
}

/// The filter popup. It stays open while boxes are ticked, so it is not a menu.
fn filter_panel(model: &Entity<Model>, cx: &App) -> AnyElement {
    let store = &model.read(cx).store;
    let filters = store.filters.clone();
    let scope = store.ui.sidebar_scope;
    let accent = theme::color(cx, "accent");
    let muted = theme::color(cx, "mutedForeground");
    let check = theme::color(cx, "foreground");
    let row =
        |id: String, label: String, checked: bool, act: Box<dyn Fn(&mut verre_client::Store)>| {
            let model = model.clone();
            div()
                .id(SharedString::from(id))
                .role(Role::MenuItemCheckBox)
                .aria_label(label.clone())
                .aria_toggled(checked.into())
                .flex()
                .items_center()
                .gap(dp(8.))
                .h(dp(28.))
                .px(dp(8.))
                .rounded(dp(6.))
                .cursor_pointer()
                .hover(|s| s.bg(accent))
                .tab_index(0)
                .focus_visible(|s| s.bg(accent))
                .child(
                    div()
                        .w(dp(14.))
                        .flex_none()
                        .children(checked.then(|| widgets::icon("check", 14., check))),
                )
                .child(div().flex_1().min_w_0().truncate().child(label))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.act(cx, |store| act(store)));
                })
        };
    let heading = |key: &str| {
        div()
            .px(dp(8.))
            .pt(dp(6.))
            .pb(dp(2.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted)
            .child(store.tr(key).to_owned())
    };
    let separator = || {
        div()
            .my(dp(4.))
            .h(px(1.))
            .flex_none()
            .bg(theme::color(cx, "border"))
    };
    let mut panel = div()
        .id("filter-panel")
        .flex()
        .flex_col()
        .w(dp(256.))
        .max_h(dp(480.))
        .overflow_y_scroll()
        .p(dp(4.))
        .text_sm()
        .font_weight(FontWeight::NORMAL)
        .child(heading("sidebar.filterScope"));
    for (value, name, key) in [
        (SidebarScope::All, "all", "sidebar.scopeAllFull"),
        (SidebarScope::Verre, "verre", "sidebar.scopeVerreFull"),
    ] {
        panel = panel.child(row(
            format!("scope:{name}"),
            store.tr(key).to_owned(),
            scope == value,
            Box::new(move |store| store.save_pref("sidebarScope", name.into(), true)),
        ));
    }
    let agents: Vec<_> = store
        .agents
        .iter()
        .filter(|agent| {
            agent.installed
                || filters.agent_ids.contains(&agent.id)
                || store.threads.values().any(|t| t.agent_id == agent.id)
        })
        .collect();
    if !agents.is_empty() {
        panel = panel
            .child(separator())
            .child(heading("sidebar.filterAgents"));
        for agent in agents {
            let mut next = filters.clone();
            let checked = next.agent_ids.contains(&agent.id);
            if checked {
                next.agent_ids.retain(|a| *a != agent.id);
            } else {
                next.agent_ids.push(agent.id.clone());
            }
            panel = panel.child(row(
                format!("agent:{}", agent.id),
                agent.name.clone(),
                checked,
                Box::new(move |store| store.set_filters(next.clone())),
            ));
        }
    }
    panel = panel.child(separator());
    let hidden = store.projects.iter().filter(|p| p.hidden).count();
    let hidden_label = if hidden > 0 {
        format!("{} ({hidden})", store.tr("sidebar.showHidden"))
    } else {
        store.tr("sidebar.showHidden").to_owned()
    };
    for (id, label, checked, which) in [
        (
            "internal",
            store.tr("sidebar.showInternal").to_owned(),
            filters.show_internal,
            0,
        ),
        (
            "archived",
            store.tr("sidebar.showArchived").to_owned(),
            filters.show_archived,
            1,
        ),
        ("hidden", hidden_label, filters.show_hidden, 2),
    ] {
        let mut next = filters.clone();
        match which {
            0 => next.show_internal = !checked,
            1 => next.show_archived = !checked,
            _ => next.show_hidden = !checked,
        }
        panel = panel.child(row(
            id.to_owned(),
            label,
            checked,
            Box::new(move |store| store.set_filters(next.clone())),
        ));
    }
    let sources: Vec<_> = THREAD_SOURCES
        .into_iter()
        .map(|source| {
            let mut next = filters.clone();
            let checked = next.sources.contains(&source);
            if checked {
                next.sources.retain(|s| *s != source);
            } else {
                next.sources.push(source);
            }
            let name = source_name(source);
            let label = store.tr(&format!("source.{name}")).to_owned();
            div().w(relative(0.5)).child(row(
                format!("source:{name}"),
                label,
                checked,
                Box::new(move |store| store.set_filters(next.clone())),
            ))
        })
        .collect();
    panel = panel
        .child(separator())
        .child(heading("sidebar.filterSources"))
        .child(div().flex().flex_wrap().children(sources));
    if filters != Default::default() || scope != SidebarScope::All {
        let model = model.clone();
        panel = panel.child(separator()).child(
            Button::new("clear-filters")
                .ghost()
                .xsmall()
                .label(store.tr("sidebar.clearFilters"))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| {
                        model.act(cx, |store| {
                            store.save_pref("sidebarScope", "all".into(), true);
                            store.set_filters(Default::default());
                        })
                    });
                }),
        );
    }
    panel.into_any_element()
}
fn project_items(
    menu: PopupMenu,
    model: Entity<Model>,
    path: &str,
    // `None` when there is nothing to archive.
    archivable: Option<usize>,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let store = &model.read(cx).store;
    let Some(project) = store.projects.iter().find(|p| p.path == path).cloned() else {
        return menu;
    };
    let local = store.host.is_none();
    let labels = (
        store.tr("sidebar.newThread"),
        store.tr(if project.pinned {
            "sidebar.unpin"
        } else {
            "sidebar.pin"
        }),
        store.tr(if project.hidden {
            "sidebar.unhide"
        } else {
            "sidebar.hide"
        }),
        store.tr("sidebar.archiveProjectThreads"),
        store.tr("open.folder"),
        store.tr("open.terminal"),
        store.tr("open.editor"),
        store.tr("open.copyPath"),
        store.tr("sidebar.remove"),
    );
    let mut menu = menu;
    if project.exists {
        let (model, path) = (model.clone(), project.path.clone());
        menu = menu.item(
            PopupMenuItem::new(labels.0)
                .icon(widgets::lucide("square-pen"))
                .on_click(move |_, _, cx| {
                    let path = path.clone();
                    model.update(cx, |model, cx| {
                        model.act(cx, |store| {
                            store.navigate(
                                Route::New {
                                    project: Some(path),
                                    agent: None,
                                },
                                false,
                            )
                        })
                    });
                }),
        );
    }
    for (label, icon, key, value) in [
        (labels.1, "pin", "pinned", !project.pinned),
        (labels.2, "eye-off", "hidden", !project.hidden),
    ] {
        let (model, path) = (model.clone(), project.path.clone());
        menu = menu.item(
            PopupMenuItem::new(label)
                .icon(widgets::lucide(icon))
                .on_click(move |_, _, cx| {
                    let path = path.clone();
                    model.update(cx, |model, cx| {
                        model.act(cx, |store| {
                            store.update_project(&path, serde_json::json!({ key: value }))
                        })
                    });
                }),
        );
    }
    {
        let (model, path, name) = (model.clone(), project.path.clone(), project.name.clone());
        menu = menu.item(
            PopupMenuItem::new(labels.3)
                .icon(widgets::lucide("archive"))
                .on_click(move |_, window, cx| match archivable {
                    Some(count) => {
                        dialogs::archive_project(model.clone(), &path, &name, count, window, cx)
                    }
                    None => model.update(cx, |model, cx| {
                        model.act(cx, |store| {
                            let message = store.tr("sidebar.archiveProjectEmpty");
                            store.toast_info(message);
                        })
                    }),
                }),
        );
    }
    if local && project.exists {
        use verre_proto::rpc::OpenTarget;
        menu = menu.separator();
        for (label, icon, target) in [
            (labels.4, "folder-open", OpenTarget::Folder),
            (labels.5, "square-terminal", OpenTarget::Terminal),
            (labels.6, "code", OpenTarget::Editor),
        ] {
            let (model, path) = (model.clone(), project.path.clone());
            menu = menu.item(
                PopupMenuItem::new(label)
                    .icon(widgets::lucide(icon))
                    .on_click(move |_, _, cx| {
                        let path = path.clone();
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| store.open_external(&path, target))
                        });
                    }),
            );
        }
    }
    let copy_path = project.path.clone();
    let copy_model = model.clone();
    let (remove_model, remove_path, remove_name) =
        (model.clone(), project.path.clone(), project.name.clone());
    menu.separator()
        .item(
            PopupMenuItem::new(labels.7)
                .icon(widgets::lucide("copy"))
                .on_click(move |_, _, cx| app_actions::copy(&copy_model, &copy_path, cx)),
        )
        .item(
            PopupMenuItem::new(labels.8)
                .icon(widgets::lucide("folder-minus"))
                .on_click(move |_, window, cx| {
                    dialogs::remove_project(
                        remove_model.clone(),
                        &remove_path,
                        &remove_name,
                        window,
                        cx,
                    )
                }),
        )
}

impl Render for SidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let store = &model.store;
        let foreground = theme::color(cx, "sidebarForeground");
        let muted = theme::color(cx, "sidebarMutedForeground");
        let hover = theme::color(cx, "sidebarRowHover");
        let search = store.tr("sidebar.search");
        let new_thread = keys::hint(model, store.tr("sidebar.newThread"), Command::NewThread);
        let collapse = keys::hint(model, store.tr("sidebar.collapse"), Command::Sidebar);
        let settings = store.tr("sidebar.settings");
        let lost = store.tr("conn.lost");
        let connection = store.connection;
        let scoped = store.ui.sidebar_scope == SidebarScope::Verre;
        let scope_label = store.tr("sidebar.scopeVerreFull");
        let settings_open = matches!(store.route, Route::Settings(_));
        let composing = matches!(store.route, Route::New { .. });
        let narrow = model.narrow;
        let pill = update_pill(store).map(|(installing, label)| {
            let model = self.model.clone();
            let border = theme::color(cx, "sidebarBorder");
            let active = theme::color(cx, "sidebarRowActive");
            div()
                .id("update-pill")
                .role(Role::Button)
                .aria_label(label.clone())
                .tab_index(0)
                .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowActive")))
                .h(dp(28.))
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(dp(6.))
                .px(dp(10.))
                .rounded_full()
                .border_1()
                .border_color(border.opacity(0.8))
                .bg(hover.opacity(0.8))
                .hover(|s| s.bg(active))
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(foreground)
                .map(|d| {
                    if installing {
                        d.child(widgets::spinner().xsmall().color(foreground))
                    } else {
                        d.child(widgets::icon(
                            "circle-arrow-up",
                            14.,
                            theme::color(cx, "primary"),
                        ))
                    }
                })
                .child(div().min_w_0().truncate().child(label))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| {
                        model.act(cx, |store| {
                            store.navigate(Route::Settings(SettingsSection::About), false)
                        })
                    });
                })
        });
        let usage_button = usage::overview_button(&self.model, cx);
        // One column no wider than its content or the room there is: the menu's own wrapper would
        // not let a long name shrink in a row.
        let switcher = hosts::switcher(&self.model, cx).map(|switcher| {
            div()
                .occlude()
                .min_w_0()
                .grid()
                .grid_cols_max_content(1)
                .child(switcher)
        });
        let _ = window;

        let header = div()
            .h(dp(48.))
            .flex_none()
            .flex()
            .items_center()
            .gap(dp(4.))
            .pl(dp(17.))
            .pr(dp(10.))
            .window_control_area(WindowControlArea::Drag)
            // macOS has its traffic lights there, so the mark and name are left out.
            .map(|d| {
                if cfg!(target_os = "macos") {
                    return d.child(div().flex_1().min_w_0().flex().children(switcher));
                }
                if let Some(switcher) = switcher {
                    return d
                        .child(
                            svg()
                                .path("verre.svg")
                                .size(rems(18. / 16.))
                                .text_color(foreground),
                        )
                        .child(div().flex_1().min_w_0().flex().child(switcher));
                }
                d.child(
                    svg()
                        .path("verre.svg")
                        .size(rems(18. / 16.))
                        .text_color(foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .ml(dp(5.))
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(store.tr("app.name")),
                )
            })
            .when(!narrow, |d| {
                let model = self.model.clone();
                d.child(
                    widgets::icon_button_xs("collapse-sidebar", "panel-left-close", collapse, cx)
                        .on_click(move |_, _, cx| app_actions::toggle_sidebar(&model, cx)),
                )
            });

        let search_row = div()
            .flex()
            .items_center()
            .gap(dp(4.))
            .child(
                div()
                    .id("sidebar-search")
                    .role(Role::Button)
                    .aria_label(search)
                    .tab_index(0)
                    .focus_visible(|s| s.bg(theme::color(cx, "sidebarRowHover")))
                    .h(dp(32.))
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(dp(10.))
                    .px(dp(10.))
                    .rounded(dp(8.))
                    .text_sm()
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(|s| s.bg(hover).text_color(foreground))
                    .child(widgets::icon("search", 16., muted))
                    .child(div().font_weight(FontWeight::MEDIUM).child(search))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(app_actions::OpenPalette), cx)
                    }),
            )
            .child({
                let model = self.model.clone();
                widgets::icon_button("new-thread", "square-pen", new_thread, cx)
                    .when(composing, |b| b.bg(theme::color(cx, "sidebarRowActive")))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| {
                                store.navigate(
                                    Route::New {
                                        project: None,
                                        agent: None,
                                    },
                                    false,
                                )
                            })
                        });
                    })
            });

        let footer = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(dp(2.))
            .px(dp(8.))
            .pt(dp(4.))
            .pb(dp(8.))
            .child({
                let model = self.model.clone();
                widgets::icon_button("settings", "settings", settings, cx)
                    .size(dp(32.))
                    .when(settings_open, |b| {
                        b.bg(theme::color(cx, "sidebarRowActive"))
                    })
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.act(cx, |store| {
                                store.navigate(Route::Settings(SettingsSection::General), false)
                            })
                        });
                    })
            })
            .children(usage_button)
            .map(|d| match pill {
                Some(pill) => d.child(pill),
                None => d.child(div().flex_1()),
            })
            .when(connection != verre_client::store::Status::Open, |d| {
                let dot = div()
                    .size(dp(6.))
                    .rounded_full()
                    .bg(theme::color(cx, "warning"));
                d.child(widgets::with_tooltip(
                    div()
                        .id("connection")
                        .flex_none()
                        .mr(dp(4.))
                        .child(motion::pulse("connection", dot)),
                    lost,
                ))
            });

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(dp(4.))
                    .px(dp(8.))
                    .pb(dp(8.))
                    .child(search_row)
                    .when(scoped, |d| {
                        let model = self.model.clone();
                        d.child(
                            div().px(dp(4.)).child(
                                Button::new("clear-scope")
                                    .outline()
                                    .xsmall()
                                    .label(scope_label)
                                    .icon(widgets::lucide("x"))
                                    .on_click(move |_, _, cx| {
                                        model.update(cx, |model, cx| {
                                            model.act(cx, |store| {
                                                store.save_pref("sidebarScope", "all".into(), true)
                                            })
                                        });
                                    }),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .id("sidebar-list")
                    .flex_1()
                    .min_h_0()
                    .on_mouse_move(cx.listener(|this, _, _, cx| this.aim(cx)))
                    .on_hover(cx.listener(|this, over: &bool, _, cx| {
                        if !over {
                            this.thaw(cx);
                        }
                    }))
                    .child(list(self.list.clone(), cx.processor(Self::row)).size_full()),
            )
            .child(footer)
    }
}
