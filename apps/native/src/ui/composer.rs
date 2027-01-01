//! The message box: draft, attachments, `/` and `@` menus, session settings, send and stop.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::base::input::{Enter, Escape, IndentInline, MoveDown, MoveUp};
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _, Size,
    button::{Button, ButtonCustomVariant, ButtonRounded, ButtonVariants as _},
    input::{InputEvent, Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::Popover,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use verre_client::{
    composer::{
        Choice, Fit, FitRow, FitSlot, choices, command_query, enter_sends, fit_slots, is_switch,
        leaving_command, matching_commands, mention_query, option_text, partition, rank_targets,
        unlisted_command,
    },
    format::{basename, relative_to_cwd, reveal_hidden},
    prefs::SendKey,
    store::{AttachmentSource, DraftNotice, Route, SendKind, Stage, Stop},
};
use verre_proto::{
    ConfigCategory, ConfigOption, ContentBlock, MentionKind, MentionTarget, SlashCommand,
    ThreadStatus,
    rpc::{AgentMentionsResult, FsFindResult},
};

use super::voice::{Settled, Typed, VoiceControl};
use super::widgets::dp;
use super::{
    lightbox,
    picker::{self, Picker},
    rows, widgets,
};
use crate::{
    model::{Model, ModelEvent},
    theme,
};

/// More queued messages than this are counted above their list, which then scrolls.
const QUEUE_SHOWN: usize = 4;
const IMAGE_LIMIT: u64 = 20 * 1024 * 1024;
const MESSAGE_LIMIT: u64 = 24 * 1024 * 1024;

/// Windows puts a screenshot on the clipboard as a bitmap, which agents do not take; a
/// browser's paste always hands over a PNG instead, so the native box matches that.
fn bmp_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Bmp).ok()?;
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(png)
}

/// What the box writes to and how it sends.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub key: String,
    pub kind: SendKind,
    /// Set for an existing thread: stop, queue and settings apply to it.
    pub thread: Option<String>,
    pub cwd: Option<String>,
    pub agent_id: String,
    pub agent_name: String,
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    /// The agent's own values, where the box knows them (a thread not started yet).
    pub defaults: BTreeMap<String, String>,
    /// Why sending is not possible right now.
    pub blocked: Option<String>,
    pub read_only: bool,
}

pub enum ComposerEvent {
    /// A setting chosen for a thread that does not exist yet.
    Option { id: String, value: String },
}

#[derive(Clone)]
enum MenuRow {
    Command(SlashCommand),
    Target(MentionTarget),
    File(String),
}

impl MenuRow {
    fn key(&self) -> String {
        match self {
            MenuRow::Command(c) => format!("/{}", c.name),
            MenuRow::Target(t) => format!("{:?}:{}", t.kind, t.insert),
            MenuRow::File(path) => format!("@{path}"),
        }
    }

    /// The heading its group goes under, and its icon.
    fn group(&self) -> (&'static str, &'static str) {
        match self {
            MenuRow::Command(_) => ("composer.commands", "slash"),
            MenuRow::Target(target) => match target.kind {
                MentionKind::Skill => ("composer.skills", "sparkles"),
                MentionKind::Plugin => ("composer.plugins", "puzzle"),
                MentionKind::App => ("composer.apps", "app-window"),
            },
            MenuRow::File(_) => ("composer.files", "file"),
        }
    }
}

struct Menu {
    /// Byte range of the token being completed.
    start: usize,
    end: usize,
    mention: bool,
    query: String,
    rows: Vec<MenuRow>,
    selected: usize,
}

/// Controls the view around the box puts into its toolbar, drawn after the add button.
pub type Leading = Rc<dyn Fn(&mut Window, &mut App) -> Vec<AnyElement>>;

pub struct Composer {
    model: Entity<Model>,
    pub leading: Option<Leading>,
    spec: Spec,
    pub input: Entity<TextareaState>,
    /// The text the box and the store last agreed on.
    synced: String,
    menu: Option<Menu>,
    search: Option<Task<()>>,
    files: (String, String, Vec<String>),
    /// The agent's `@` catalogue, kept for half a minute per agent and folder.
    targets: Option<(String, Instant, Vec<MentionTarget>)>,
    target_load: Option<(String, Task<()>)>,
    menu_scroll: ScrollHandle,
    caret: usize,
    max_rows: usize,
    previews: HashMap<u64, Arc<Image>>,
    /// The open setting list, by option id.
    picker: Option<(String, Entity<Picker>)>,
    more_open: bool,
    /// The setting last chosen inside More options.
    more_picked: Option<String>,
    fit: Fit,
    voice: (Entity<VoiceControl>, [Subscription; 2]),
    /// Sending waits for the words still on their way.
    sends_after_voice: bool,
    _ticker: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    pub fn new(
        model: Entity<Model>,
        spec: Spec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 12)
                .placeholder(placeholder(model.read(cx), &spec))
        });
        let voice = Self::new_voice(&model, &input, window, cx);
        cx.on_release(|this: &mut Self, cx| this.voice.0.update(cx, |voice, cx| voice.leave(cx)))
            .detach();
        let subscriptions = vec![
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.changed(window, cx),
                    InputEvent::Blur => this.close_menu_later(cx),
                    _ => {}
                },
            ),
            cx.observe_in(&model, window, |this, _, window, cx| this.sync(window, cx)),
            // Moving the caret out of a token closes its menu, and into one opens it.
            cx.observe(&input, |this, input, cx| {
                let input = input.read(cx);
                let (caret, same) = (input.cursor(), input.value() == this.synced.as_str());
                if caret != this.caret {
                    this.caret = caret;
                    if same {
                        this.update_menu(cx);
                    }
                }
            }),
            cx.subscribe_in(&model, window, |this, _, event, window, cx| {
                match event {
                    ModelEvent::FocusComposer(key) if *key == this.spec.key && !this.aside(cx) => {
                        this.focus(window, cx)
                    }
                    // Files dropped anywhere in the window belong to the box in use.
                    ModelEvent::Drop(paths) if !this.aside(cx) => this.add_paths(paths.clone(), cx),
                    _ => {}
                }
            }),
        ];
        let mut this = Self {
            model,
            leading: None,
            spec,
            input,
            synced: String::new(),
            menu: None,
            search: None,
            files: Default::default(),
            targets: None,
            target_load: None,
            menu_scroll: ScrollHandle::new(),
            caret: 0,
            max_rows: 12,
            previews: HashMap::new(),
            picker: None,
            more_open: false,
            more_picked: None,
            fit: Fit::default(),
            voice,
            sends_after_voice: false,
            // Reset times and snapshot ages in the limit chips move on their own.
            _ticker: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
            _subscriptions: subscriptions,
        };
        this.sync(window, cx);
        this.aim_voice(cx);
        this
    }

    /// The box is in the pane not in use.
    fn aside(&self, cx: &App) -> bool {
        match (&self.spec.thread, self.model.read(cx).store.beside_route()) {
            (Some(thread), Some(Route::Thread(beside))) => thread == beside,
            (None, Some(Route::New { .. })) => true,
            _ => false,
        }
    }

    fn new_voice(
        model: &Entity<Model>,
        input: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<VoiceControl>, [Subscription; 2]) {
        let voice = cx.new(|cx| VoiceControl::new(model.clone(), input.clone(), cx));
        let settled = cx.subscribe_in(&voice, window, |this, _, event: &Settled, window, cx| {
            if this.sends_after_voice && event.complete {
                // Still set, which has the message go at once.
                this.send(window, cx);
            }
            this.sends_after_voice = false;
            cx.notify();
        });
        let typed = cx.subscribe_in(&voice, window, |this, _, _: &Typed, window, cx| {
            this.changed(window, cx)
        });
        (voice, [settled, typed])
    }

    /// The microphone of a box that can be typed in.
    pub fn voice(&self) -> Option<Entity<VoiceControl>> {
        (!self.spec.read_only).then(|| self.voice.0.clone())
    }

    fn aim_voice(&mut self, cx: &mut Context<Self>) {
        let spec = &self.spec;
        self.voice.0.update(cx, |voice, cx| {
            voice.set_target(&spec.key, spec.cwd.as_deref(), &spec.agent_name, cx);
            if spec.read_only {
                voice.cancel(cx);
            }
        });
    }

    pub fn set_spec(&mut self, spec: Spec, window: &mut Window, cx: &mut Context<Self>) {
        if spec == self.spec {
            return;
        }
        let key_changed = spec.key != self.spec.key;
        let placeholder = placeholder(self.model.read(cx), &spec);
        self.spec = spec;
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx)
        });
        if key_changed {
            self.sends_after_voice = false;
            // The old one types what is still coming into the draft it belongs to.
            self.voice.0.update(cx, |voice, cx| voice.leave(cx));
            self.voice = Self::new_voice(&self.model, &self.input, window, cx);
            self.menu = None;
            self.picker = None;
            self.more_open = false;
            self.synced = "\u{0}".into();
            self.sync(window, cx);
        }
        self.aim_voice(cx);
        cx.notify();
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A read-only box is for copying out of, not for typing into.
        if self.spec.read_only {
            return;
        }
        self.input.update(cx, |input, cx| {
            input.focus(window, cx);
            let end = input.text().len();
            input.set_selected_range(end..end, cx);
        });
    }

    /// Puts a block such as a quote at the caret, on lines of its own.
    pub fn insert_block(&mut self, block: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let range = input.selected_range();
        let (text, caret) =
            verre_client::quote::insert_block(&input.value(), range.start, range.end, block);
        widgets::edit_text(&self.input, &text, caret, window, cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.changed(window, cx);
    }

    fn draft_text(&self, cx: &App) -> String {
        self.model
            .read(cx)
            .store
            .drafts
            .get(&self.spec.key)
            .map(|d| d.text.clone())
            .unwrap_or_default()
    }

    /// Takes over changes the store made: a sent draft, a restored message.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.draft_text(cx);
        if text != self.synced {
            self.synced = text.clone();
            self.input.update(cx, |input, cx| {
                let end = text.len();
                input.set_value(text, window, cx);
                // As a browser does when a box's value is replaced: the caret goes to the end.
                input.set_selected_range(end..end, cx);
            });
        }
        cx.notify();
    }

    fn changed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        if value == self.synced {
            return;
        }
        self.synced = value.clone();
        let key = self.spec.key.clone();
        self.model.update(cx, |model, cx| {
            model.act(cx, |store| {
                store.update_draft(&key, |draft| draft.text = value)
            })
        });
        self.update_menu(cx);
    }

    fn update_menu(&mut self, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let cursor = input.cursor().min(input.value().len());
        let value = input.value().to_string();
        let Some(before) = value.get(..cursor) else {
            self.menu = None;
            return cx.notify();
        };
        let previous = self.menu.take();
        let selected_key = previous
            .as_ref()
            .and_then(|m| m.rows.get(m.selected))
            .map(MenuRow::key);
        let menu = if let Some(query) = command_query(before) {
            let rows: Vec<MenuRow> = matching_commands(&self.spec.commands, query)
                .into_iter()
                .cloned()
                .map(MenuRow::Command)
                .collect();
            Some(Menu {
                start: 0,
                end: cursor,
                mention: false,
                query: query.to_owned(),
                rows,
                selected: 0,
            })
        } else if let Some((at, query)) =
            mention_query(before).filter(|_| self.spec.cwd.is_some() && !self.spec.read_only)
        {
            self.search_files(query.to_owned(), cx);
            let targets = self.matching_targets(query, cx);
            let rows = targets
                .into_iter()
                .map(MenuRow::Target)
                .chain(self.kept_files(query).into_iter().map(MenuRow::File))
                .collect();
            Some(Menu {
                start: at,
                end: cursor,
                mention: true,
                query: query.to_owned(),
                rows,
                selected: 0,
            })
        } else {
            None
        };
        self.menu = menu.map(|mut menu| {
            let same = previous
                .as_ref()
                .is_some_and(|p| p.mention == menu.mention && p.query == menu.query);
            if same && let Some(key) = &selected_key {
                menu.selected = menu.rows.iter().position(|r| r.key() == *key).unwrap_or(0);
            }
            menu
        });
        cx.notify();
    }

    fn matching_targets(&mut self, query: &str, cx: &mut Context<Self>) -> Vec<MentionTarget> {
        let Some(cwd) = self.spec.cwd.clone() else {
            return Vec::new();
        };
        let offered = self
            .model
            .read(cx)
            .store
            .agents
            .iter()
            .any(|a| a.id == self.spec.agent_id && a.capabilities.mention_targets);
        if !offered {
            return Vec::new();
        }
        let key = format!("{}\n{cwd}", self.spec.agent_id);
        let kept = self.targets.as_ref().filter(|(k, ..)| *k == key);
        let fresh = kept.is_some_and(|(_, at, _)| at.elapsed() < Duration::from_secs(30));
        let matching = kept.map_or_else(Vec::new, |(_, _, list)| {
            rank_targets(list, query).into_iter().cloned().collect()
        });
        if !fresh && self.target_load.as_ref().is_none_or(|(k, _)| *k != key) {
            let receiver = self.model.update(cx, |model, cx| {
                model.ask::<AgentMentionsResult>(
                    cx,
                    "agents.mentions",
                    serde_json::json!({"agentId": self.spec.agent_id, "cwd": cwd}),
                )
            });
            let loaded = key.clone();
            let task = cx.spawn(async move |this, cx| {
                let result = receiver.await;
                let _ = this.update(cx, |this, cx| {
                    this.target_load = None;
                    // A failed read is asked again the next time the menu opens.
                    if let Ok(Ok(result)) = result {
                        this.targets = Some((loaded, Instant::now(), result.targets));
                        this.update_menu(cx);
                    }
                });
            });
            self.target_load = Some((key, task));
        }
        matching
    }

    /// Results of the last search that still match, while the next one runs.
    fn kept_files(&self, query: &str) -> Vec<String> {
        let (cwd, _, files) = &self.files;
        if Some(cwd) != self.spec.cwd.as_ref() {
            return Vec::new();
        }
        let needle: Vec<char> = query.to_lowercase().replace('\\', "/").chars().collect();
        files
            .iter()
            .filter(|path| {
                let mut at = 0;
                for c in path.to_lowercase().replace('\\', "/").chars() {
                    if needle.get(at) == Some(&c) {
                        at += 1;
                    }
                }
                at == needle.len()
            })
            .cloned()
            .collect()
    }

    fn search_files(&mut self, query: String, cx: &mut Context<Self>) {
        let Some(cwd) = self.spec.cwd.clone() else {
            return;
        };
        if self.files.0 == cwd && self.files.1 == query {
            return;
        }
        let model = self.model.clone();
        self.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            let receiver = model.update(cx, |model, cx| {
                model.ask::<FsFindResult>(
                    cx,
                    "fs.find",
                    serde_json::json!({"cwd": cwd, "query": query, "limit": 30}),
                )
            });
            let Ok(Ok(result)) = receiver.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.files = (cwd, query, result.paths);
                this.update_menu(cx);
            });
        }));
    }

    fn close_menu_later(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.menu = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn accept(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let Some(row) = menu.rows.get(row).cloned() else {
            return;
        };
        let value = self.input.read(cx).value().to_string();
        let (insert, mentioned) = match &row {
            MenuRow::Command(command) => (format!("/{} ", command.name), None),
            MenuRow::Target(target) => (format!("{} ", target.insert), None),
            MenuRow::File(path) => (format!("@{path} "), Some(path.clone())),
        };
        let tail = value.get(menu.end..).unwrap_or_default();
        let tail = tail.strip_prefix(' ').unwrap_or(tail);
        let next = format!("{}{insert}{tail}", &value[..menu.start]);
        let caret = menu.start + insert.len();
        self.synced = next.clone();
        let key = self.spec.key.clone();
        let text = next.clone();
        self.model.update(cx, |model, cx| {
            model.act(cx, |store| {
                store.update_draft(&key, |draft| {
                    draft.text = text;
                    if let Some(path) = mentioned
                        && !draft.mentioned.contains(&path)
                    {
                        draft.mentioned.push(path);
                    }
                })
            })
        });
        widgets::edit_text(&self.input, &next, caret, window, cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.menu.as_mut().filter(|m| !m.rows.is_empty()) else {
            return false;
        };
        let len = menu.rows.len() as isize;
        menu.selected = (menu.selected as isize + delta).rem_euclid(len) as usize;
        // Headings are rows of the list too.
        let mut headings = 0;
        let mut last = None;
        for row in menu.rows.iter().take(menu.selected + 1) {
            if last != Some(row.group().0) {
                last = Some(row.group().0);
                headings += 1;
            }
        }
        self.menu_scroll.scroll_to_item(menu.selected + headings);
        cx.notify();
        true
    }

    /// Whether the keyboard is in the message box itself.
    fn typing(&self, window: &Window, cx: &App) -> bool {
        self.input.focus_handle(cx).is_focused(window)
    }

    fn sending(&self, cx: &App) -> bool {
        self.model.read(cx).store.is_sending(&self.spec.key)
    }

    fn can_send(&self, cx: &App) -> bool {
        let store = &self.model.read(cx).store;
        let draft = store.drafts.get(&self.spec.key);
        let has_content =
            draft.is_some_and(|d| !d.text.trim().is_empty() || !d.attachments.is_empty());
        let leaving =
            draft.is_some_and(|d| leaving_command(&d.text, &self.spec.commands).is_some());
        has_content
            && !self.spec.read_only
            && self.spec.blocked.is_none()
            && !leaving
            && !store.is_sending(&self.spec.key)
    }

    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // While speech is still being typed out, sending waits for it. Asked again, it goes at once.
        let waited = std::mem::take(&mut self.sends_after_voice);
        if !waited && self.voice.0.read(cx).busy() {
            if self.spec.blocked.is_none() && !self.sending(cx) {
                self.sends_after_voice = true;
                self.voice
                    .0
                    .update(cx, |voice, cx| voice.finish_speaking(cx));
                cx.notify();
            }
            return;
        }
        if !self.can_send(cx) {
            return;
        }
        let key = self.spec.key.clone();
        let text = self.draft_text(cx);
        if let Some(thread) = self.spec.thread.clone() {
            let side = text
                .strip_prefix("/btw")
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                .map(str::trim)
                .filter(|_| self.spec.commands.iter().any(|c| c.name == "btw"))
                .filter(|_| self.model.read(cx).store.can_ask_side(&thread));
            if let Some(question) = side.map(str::to_owned) {
                let has_images = self
                    .model
                    .read(cx)
                    .store
                    .drafts
                    .get(&key)
                    .is_some_and(|d| !d.attachments.is_empty());
                self.model.update(cx, |model, cx| {
                    model.act(cx, |store| {
                        if has_images {
                            let message = store.tr("side.textOnly");
                            store.toast_error(message);
                            return;
                        }
                        store.open_drawer(verre_client::store::RightDrawer::Side);
                        if question.is_empty() || store.ask_side(&thread, &question) {
                            store.update_draft(&key, |draft| draft.text.clear());
                        }
                    })
                });
                return;
            }
        }
        let kind = self.spec.kind.clone();
        self.menu = None;
        self.model.update(cx, |model, cx| {
            model.act(cx, |store| store.send_draft(&key, kind))
        });
        self.sync(window, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.spec.thread.clone() else {
            return;
        };
        self.model.update(cx, |model, cx| {
            model.act(cx, |store| store.interrupt(&thread))
        });
    }

    // --- attachments ----------------------------------------------------------------------------

    fn takes_images(&self, cx: &App) -> bool {
        self.model
            .read(cx)
            .store
            .agents
            .iter()
            .find(|a| a.id == self.spec.agent_id)
            .is_none_or(|a| a.capabilities.image_input)
    }

    /// Adds in-memory images, enforcing the per-image and per-message limits.
    fn add_images(&mut self, images: Vec<(String, u64, AttachmentSource)>, cx: &mut Context<Self>) {
        if self.spec.read_only {
            return;
        }
        let target = self.target(cx);
        attach_images(&self.model, &target, images, cx);
    }
    /// Image files are uploaded; anything else is mentioned by path.
    pub fn add_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if self.spec.read_only {
            return;
        }
        let target = self.target(cx);
        attach_paths(&self.model, &target, paths, cx);
    }

    /// The draft files go to, which outlives the box when the user moves on while picking.
    fn target(&self, cx: &App) -> Target {
        Target {
            key: self.spec.key.clone(),
            cwd: self.spec.cwd.clone().unwrap_or_default(),
            agent_name: self.spec.agent_name.clone(),
            takes_images: self.takes_images(cx),
        }
    }
    /// Takes images and files from the clipboard; false lets the text paste happen.
    fn paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut images = Vec::new();
        let mut paths = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    // Windows puts a screenshot on the clipboard as a bitmap, which agents
                    // do not take; a browser's paste always hands over a PNG instead.
                    let (mime, bytes) = match image.format {
                        ImageFormat::Bmp => match bmp_to_png(&image.bytes) {
                            Some(png) => ("image/png".to_owned(), png),
                            None => continue,
                        },
                        format => (format.mime_type().to_owned(), image.bytes.clone()),
                    };
                    images.push((
                        mime,
                        bytes.len() as u64,
                        AttachmentSource::Bytes(bytes.into()),
                    ));
                }
                ClipboardEntry::ExternalPaths(external) => {
                    paths.extend(external.paths().iter().cloned());
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if images.is_empty() && paths.is_empty() {
            return false;
        }
        self.add_images(images, cx);
        if !paths.is_empty() {
            self.add_paths(paths, cx);
        }
        true
    }

    fn pick_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        let (model, target) = (self.model.clone(), self.target(cx));
        window
            .spawn(cx, async move |cx| {
                if let Ok(Ok(Some(paths))) = receiver.await {
                    let _ = cx.update(|_, cx| attach_paths(&model, &target, paths, cx));
                }
            })
            .detach();
    }
    fn preview(&mut self, id: u64, mime: &str, cx: &mut Context<Self>) -> Option<Arc<Image>> {
        if let Some(image) = self.previews.get(&id) {
            return Some(image.clone());
        }
        let format = match mime {
            "image/png" => ImageFormat::Png,
            "image/jpeg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::Webp,
            _ => return None,
        };
        let source = self.model.read(cx).store.attachment_source(id).cloned();
        match source {
            Some(AttachmentSource::Bytes(bytes)) => {
                let image = Arc::new(Image::from_bytes(format, bytes.to_vec()));
                self.previews.insert(id, image.clone());
                Some(image)
            }
            Some(AttachmentSource::Path(path)) => {
                let bytes = std::fs::read(path).ok()?;
                let image = Arc::new(Image::from_bytes(format, bytes));
                self.previews.insert(id, image.clone());
                Some(image)
            }
            None => {
                let model = self.model.clone();
                cx.defer(move |cx| {
                    model.update(cx, |model, cx| {
                        model.act(cx, |store| store.load_attachment(id))
                    });
                });
                None
            }
        }
    }

    // --- rendering ------------------------------------------------------------------------------

    fn set_option(&mut self, id: String, value: String, cx: &mut Context<Self>) {
        match self.spec.thread.clone() {
            Some(thread) => self.model.update(cx, |model, cx| {
                model.act(cx, |store| {
                    let option = store
                        .open
                        .get(&thread)
                        .and_then(|t| t.options.iter().find(|o| o.id == id).cloned());
                    let chosen = value.clone();
                    let (thread_id, option_id) = (thread.clone(), id.clone());
                    store.set_option(&thread_id, &option_id, &chosen, move |store, applied| {
                        if let (true, Some(option)) = (applied, option) {
                            remember_option(store, &thread, &option, &value);
                        }
                    });
                })
            }),
            None => cx.emit(ComposerEvent::Option { id, value }),
        }
    }

    fn toggle_picker(&mut self, id: &str, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !open {
            if self.picker.as_ref().is_some_and(|(open, _)| open == id) {
                self.picker = None;
                cx.notify();
            }
            return;
        }
        let Some(option) = self.spec.options.iter().find(|o| o.id == id).cloned() else {
            return;
        };
        let store = &self.model.read(cx).store;
        let locale = store.language();
        let labels = picker::Labels {
            title: option_text(locale, &option.name),
            empty: store.tr("palette.empty").to_owned(),
            reset: store.tr("composer.resetDefault").to_owned(),
        };
        let list = choices(&option, locale);
        let default = self.spec.defaults.get(id).cloned();
        let entity = cx.entity().downgrade();
        let option_id = option.id.clone();
        let pick: picker::Pick = Rc::new(move |value, _, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.picker = None;
                if this.more_open {
                    this.more_picked = Some(option_id.clone());
                }
                this.set_option(option_id.clone(), value.to_owned(), cx);
                cx.notify();
            });
        });
        let current = option.current_value.clone();
        let picker = cx.new(|cx| Picker::new(labels, list, current, default, pick, window, cx));
        let focus = picker.read(cx).focus.clone();
        self.picker = Some((option.id, picker));
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn pickers(&self, cx: &mut Context<Self>) -> Pickers {
        Pickers {
            composer: cx.weak_entity(),
            locale: self.model.read(cx).store.language(),
            defaults: self.spec.defaults.clone(),
            disabled: self.spec.read_only,
            open: self.picker.clone(),
        }
    }

    fn more_button(&mut self, rest: Vec<ConfigOption>, cx: &mut Context<Self>) -> AnyElement {
        let store = &self.model.read(cx).store;
        let locale = store.language();
        let label = store.tr("composer.moreOptions");
        let pickers = self.pickers(cx);
        let weak = cx.weak_entity();
        let disabled = self.spec.read_only;
        Popover::new("more-options")
            .anchor(Anchor::BottomLeft)
            .p(dp(6.))
            .trigger(
                widgets::invocable(widgets::icon_button(
                    "more-options-trigger",
                    "sliders-horizontal",
                    label,
                    cx,
                ))
                .disabled(disabled),
            )
            .open(self.more_open)
            .on_open_change(move |open, _, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.more_open = *open;
                    this.more_picked = None;
                    if !open {
                        this.picker = None;
                    }
                    cx.notify();
                });
            })
            .content(move |_, _, cx| {
                let muted = theme::color(cx, "mutedForeground");
                div()
                    .flex()
                    .flex_col()
                    .gap(dp(2.))
                    .w(dp(320.))
                    .children(rest.iter().map(|option| {
                        let name = option_text(locale, &option.name);
                        let about = option
                            .description
                            .as_deref()
                            .map_or_else(|| name.clone(), |d| option_text(locale, d));
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_x(dp(12.))
                            .pl(dp(8.))
                            .child(widgets::with_tooltip(
                                div()
                                    .id(SharedString::from(format!("more:{}", option.id)))
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(name),
                                about,
                            ))
                            .child(option_picker(&pickers, option, Shape::Full, cx))
                    }))
            })
            .into_any_element()
    }
    /// Measures the settings at their natural width and decides which ones shrink.
    fn fit_probe(
        &self,
        primary: Vec<ConfigOption>,
        has_extra: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entity = cx.entity();
        canvas(
            move |bounds, window, cx| {
                let composer = entity.read(cx);
                let locale = composer.model.read(cx).store.language();
                let defaults = composer.spec.defaults.clone();
                let width = |button: Button, window: &mut Window, cx: &mut App| {
                    let space = size(AvailableSpace::MinContent, AvailableSpace::MinContent);
                    f32::from(
                        button
                            .into_any_element()
                            .layout_as_root(space, window, cx)
                            .width,
                    )
                };
                let scale = f32::from(window.rem_size()) / 16.0;
                let mut slots = Vec::with_capacity(primary.len());
                for option in &primary {
                    let button = option_trigger(
                        SharedString::from(format!("probe:{}", option.id)),
                        option,
                        locale,
                        defaults.get(&option.id).map(String::as_str),
                        Shape::Full,
                        cx,
                    );
                    let max = match option.category {
                        ConfigCategory::Model => 208.,
                        ConfigCategory::ThoughtLevel => 120.,
                        _ => 160.,
                    };
                    slots.push(FitSlot {
                        width: width(button, window, cx).min(max * scale),
                        model: option.category == ConfigCategory::Model,
                        danger: current_choice(option, locale).is_some_and(|c| c.danger),
                    });
                }
                let icon = primary
                    .iter()
                    .find(|o| o.category != ConfigCategory::Model)
                    .or(primary.first())
                    .map_or(0.0, |option| {
                        let button =
                            option_trigger("probe-icon", option, locale, None, Shape::Icon, cx);
                        width(button, window, cx)
                    });
                let more = widgets::icon_button("probe-more", "sliders-horizontal", "", cx);
                let row = FitRow {
                    model_min: 88. * scale,
                    icon,
                    more: width(more, window, cx),
                    gap: 2. * scale,
                    available: f32::from(bounds.size.width),
                    has_extra,
                };
                let next = fit_slots(&slots, row);
                if next != entity.read(cx).fit {
                    let entity = entity.clone();
                    cx.defer(move |cx| {
                        entity.update(cx, |this, cx| {
                            this.fit = next;
                            cx.notify();
                        })
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }

    fn add_menu(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = &self.model.read(cx).store;
        let attach = store.tr("composer.attach");
        let mention = store.tr("composer.mentionFile");
        let command = store.tr("composer.slashCommand");
        let has_cwd = self.spec.cwd.is_some();
        let has_commands = !self.spec.commands.is_empty();
        let no_images = (!self.takes_images(cx)).then(|| {
            let name = &self.spec.agent_name;
            self.model
                .read(cx)
                .store
                .trv("composer.noImages", &[("agent", name)])
        });
        let entity = cx.entity();
        widgets::invocable(widgets::icon_button("composer-add", "plus", attach, cx))
            .disabled(self.spec.read_only)
            .dropdown_menu(move |menu, _, _| {
                let attach_entity = entity.clone();
                let spoken = match &no_images {
                    Some(hint) => format!("{attach}. {hint}"),
                    None => attach.to_string(),
                };
                let item = match no_images.clone() {
                    None => PopupMenuItem::new(attach),
                    Some(hint) => PopupMenuItem::element(move |_, cx| {
                        div().flex().flex_col().child(attach).child(
                            div()
                                .text_xs()
                                .text_color(theme::color(cx, "mutedForeground"))
                                .child(hint.clone()),
                        )
                    }),
                };
                let item = item.accessibility_label(spoken);
                let mut menu = menu.item(item.icon(widgets::lucide("image-plus")).on_click(
                    move |_, window, cx| {
                        attach_entity.update(cx, |this, cx| this.pick_files(window, cx))
                    },
                ));
                for (show, label, icon, prefix) in [
                    (has_cwd, mention, "at-sign", "@"),
                    (has_commands, command, "slash", "/"),
                ] {
                    if !show {
                        continue;
                    }
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .icon(widgets::lucide(icon))
                            .on_click(move |_, window, cx| {
                                entity
                                    .update(cx, |this, cx| this.insert_trigger(prefix, window, cx))
                            }),
                    );
                }
                menu
            })
    }

    fn insert_trigger(&mut self, prefix: &str, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        let cursor = self.input.read(cx).cursor().min(value.len());
        let (next, caret) = if prefix == "/" {
            if value.starts_with('/') {
                let end = value.find(char::is_whitespace).unwrap_or(value.len());
                (value.clone(), end)
            } else {
                (format!("/{value}"), 1)
            }
        } else {
            let before = &value[..cursor];
            let space = if before.is_empty() || before.ends_with(char::is_whitespace) {
                ""
            } else {
                " "
            };
            (
                format!("{before}{space}@{}", &value[cursor..]),
                cursor + space.len() + 1,
            )
        };
        widgets::edit_text(&self.input, &next, caret, window, cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.changed(window, cx);
        self.update_menu(cx);
    }

    fn queue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let model = self.model.read(cx);
        let store = &model.store;
        let thread_id = self.spec.thread.clone()?;
        let thread = store.open.get(&thread_id)?;
        if thread.queue.is_empty() && thread.steering.is_empty() {
            return None;
        }
        let running = matches!(
            thread.summary.status,
            ThreadStatus::Running | ThreadStatus::AwaitingInput
        );
        let label = store.tr(if running {
            "composer.queued"
        } else {
            "composer.queueHeld"
        });
        let cancel = store.tr("composer.cancelQueued");
        let send_label = store.tr("composer.sendQueued");
        let send = !running && !self.spec.read_only;
        let muted = theme::color(cx, "mutedForeground");
        let entries: Vec<(String, String)> = thread
            .queue
            .iter()
            .map(|message| (message.id.clone(), queued_line(&message.content)))
            .collect();
        let first = entries.first().map(|(id, _)| id.clone());
        let waiting = store.tr("composer.steering").to_owned();
        let hint = store.tr("composer.steeringHint").to_owned();
        let steering: Vec<AnyElement> = thread
            .steering
            .iter()
            .map(|message| {
                let row = div()
                    .id(SharedString::from(format!("steering:{}", message.id)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(dp(8.))
                    .px(dp(8.))
                    .py(dp(2.))
                    .rounded(dp(8.))
                    .bg(theme::color(cx, "muted"))
                    .text_xs()
                    .child(div().flex_none().text_color(muted).child(waiting.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(queued_line(&message.content)),
                    );
                widgets::with_tooltip(row, hint.clone()).into_any_element()
            })
            .collect();
        let count = (entries.len() > QUEUE_SHOWN).then(|| {
            div()
                .px(dp(8.))
                .text_xs()
                .text_color(muted)
                .child(store.trv("composer.queuedCount", &[("n", &entries.len().to_string())]))
        });
        let list = div()
            .id("queue")
            .max_h(dp(128.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(dp(2.))
            .children(steering)
            .children(entries.into_iter().map(|(id, line)| {
                let entity = self.model.clone();
                let thread = thread_id.clone();
                let queue_id = id.clone();
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(dp(8.))
                    .px(dp(8.))
                    .py(dp(2.))
                    .rounded(dp(8.))
                    .bg(theme::color(cx, "muted"))
                    .text_xs()
                    .child(div().flex_none().text_color(muted).child(label))
                    .child(div().flex_1().min_w_0().truncate().child(line))
                    .when(send && first.as_ref() == Some(&id), |d| {
                        let model = self.model.clone();
                        let thread = thread_id.clone();
                        d.child(
                            Button::new("send-queued")
                                .ghost()
                                .xsmall()
                                .label(send_label)
                                .on_click(move |_, _, cx| {
                                    model.update(cx, |m, cx| {
                                        m.act(cx, |store| store.send_queued(&thread))
                                    });
                                }),
                        )
                    })
                    .child(
                        widgets::icon_button_xs(
                            SharedString::from(format!("unqueue:{id}")),
                            "x",
                            cancel,
                            cx,
                        )
                        .on_click(move |_, _, cx| {
                            let (thread, queue_id) = (thread.clone(), queue_id.clone());
                            entity.update(cx, |model, cx| {
                                model.act(cx, |store| store.cancel_queued(&thread, &queue_id))
                            });
                        }),
                    )
            }));
        Some(
            div()
                .flex()
                .flex_col()
                .gap(dp(2.))
                .children(count)
                .child(list)
                .into_any_element(),
        )
    }

    fn warnings(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let model = self.model.read(cx);
        let store = &model.store;
        let key = self.spec.key.clone();
        let mut warnings = Vec::new();
        let warning = theme::color(cx, "warningForeground");
        let line = |id: &str, text: String| {
            div()
                .id(ElementId::Name(id.to_owned().into()))
                .flex()
                .items_center()
                .gap(dp(6.))
                .px(dp(8.))
                .py(dp(4.))
                .rounded(dp(8.))
                .bg(theme::color(cx, "warningSurface"))
                .text_xs()
                .text_color(warning)
                .child(widgets::icon("triangle-alert", 14., warning))
                .child(div().flex_1().min_w_0().child(text))
        };
        if store.unconfirmed_drafts.contains(&key) {
            let send_anyway = store.tr("composer.resendAnyway");
            let dismiss = store.tr("common.close");
            let (model_a, key_a) = (self.model.clone(), key.clone());
            let (model_b, key_b) = (self.model.clone(), key.clone());
            let entity = cx.entity();
            warnings.push(
                line(
                    "unconfirmed",
                    store.tr("composer.deliveryUnknown").to_owned(),
                )
                .child(
                    Button::new("send-anyway")
                        .outline()
                        .xsmall()
                        .label(send_anyway)
                        .disabled(self.spec.blocked.is_some() || self.sending(cx))
                        .on_click(move |_, window, cx| {
                            let key = key_a.clone();
                            model_a.update(cx, |model, cx| {
                                model.act(cx, |store| store.confirm_verbatim_resend(&key))
                            });
                            entity.update(cx, |this, cx| this.send(window, cx));
                        }),
                )
                .child(
                    widgets::icon_button_xs("dismiss-unconfirmed", "x", dismiss, cx).on_click(
                        move |_, _, cx| {
                            let key = key_b.clone();
                            model_b.update(cx, |model, cx| {
                                model.act(cx, |store| store.dismiss_unconfirmed_draft(&key))
                            });
                        },
                    ),
                )
                .into_any_element(),
            );
        }
        if store.drafts_unsaved.is_some() && store.drafts.contains_key(&key) {
            let error = store.drafts_unsaved.as_deref().unwrap_or_default();
            let text = store.trv("native.draftUnsaved", &[("error", error)]);
            warnings.push(line("draft-unsaved", text).into_any_element());
        }
        if let Some(notice) = store.draft_notices.get(&key) {
            let text = store.tr(match notice {
                DraftNotice::NotKept => "composer.draftNotKept",
                DraftNotice::ImagesLost => "composer.draftImagesLost",
            });
            let (model, id, close) = (self.model.clone(), key.clone(), store.tr("common.close"));
            warnings.push(
                line("draft-notice", text.to_owned())
                    .child(
                        widgets::icon_button_xs("dismiss-draft-notice", "x", close, cx).on_click(
                            move |_, _, cx| {
                                model.update(cx, |model, cx| {
                                    model.act(cx, |store| store.dismiss_draft_notice(&id))
                                });
                            },
                        ),
                    )
                    .into_any_element(),
            );
        }
        let draft = store.drafts.get(&key);
        if let Some(draft) = draft {
            if let Some(command) = leaving_command(&draft.text, &self.spec.commands) {
                let text = store.trv(
                    "composer.leavesThread",
                    &[("command", &format!("/{command}"))],
                );
                warnings.push(line("leaving", text).into_any_element());
            } else if let Some(command) =
                unlisted_command(&draft.text, &self.spec.commands, draft.attachments.len())
            {
                let offered = self.menu.as_ref().is_some_and(|m| {
                    !m.mention
                        && !m.rows.is_empty()
                        && !m.rows.iter().any(|r| r.key() == format!("/{command}"))
                });
                if !offered && !self.spec.commands.is_empty() {
                    let text = store.trv(
                        "composer.unlistedCommand",
                        &[("command", &format!("/{command}"))],
                    );
                    warnings.push(line("unlisted", text).into_any_element());
                }
            }
        }
        warnings
    }

    fn menu_view(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        if !menu.mention && menu.rows.is_empty() {
            return None;
        }
        let store = &self.model.read(cx).store;
        let muted = theme::color(cx, "mutedForeground");
        let selected = menu.selected;
        let heading = |key: &str| {
            div()
                .px(dp(8.))
                .py(dp(2.))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .child(store.tr(key).to_owned())
                .into_any_element()
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut group = None;
        for (index, row) in menu.rows.iter().enumerate() {
            let (title, icon) = row.group();
            if group != Some(title) {
                group = Some(title);
                rows.push(heading(title));
            }
            let (label, detail) = match row {
                MenuRow::Command(command) => (
                    format!("/{}", command.name),
                    command
                        .description
                        .clone()
                        .or_else(|| command.input_hint.clone())
                        .unwrap_or_default(),
                ),
                MenuRow::Target(target) => (
                    target.name.clone(),
                    target.description.clone().unwrap_or_default(),
                ),
                MenuRow::File(path) => (basename(path).to_owned(), path.clone()),
            };
            let command = matches!(row, MenuRow::Command(_));
            rows.push(
                div()
                    .id(("menu-row", index))
                    .flex()
                    .items_center()
                    .gap(dp(8.))
                    .px(dp(8.))
                    .py(dp(4.))
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .when(index == selected, |d| d.bg(theme::color(cx, "accent")))
                    .child(widgets::icon(icon, 14., muted))
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .when(command, |d| d.font_family(rows::mono(cx)))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(detail),
                    )
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if let Some(menu) = &mut this.menu
                            && menu.selected != index
                        {
                            menu.selected = index;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            window.prevent_default();
                            this.accept(index, window, cx);
                        }),
                    )
                    .into_any_element(),
            );
        }
        if rows.is_empty() {
            rows.push(heading("composer.files"));
            rows.push(
                div()
                    .px(dp(8.))
                    .py(dp(4.))
                    .text_color(muted)
                    .child(store.tr("composer.noFiles").to_owned())
                    .into_any_element(),
            );
        }
        Some(
            div()
                .id("composer-menu")
                .absolute()
                .bottom(relative(1.))
                .left_0()
                .right_0()
                .mb(dp(4.))
                .flex()
                .flex_col()
                .max_h(dp(256.))
                .overflow_y_scroll()
                .track_scroll(&self.menu_scroll)
                .occlude()
                .p(dp(4.))
                .rounded(dp(12.))
                .border_1()
                .border_color(theme::color(cx, "border"))
                .bg(theme::color(cx, "popover"))
                .shadow_lg()
                .text_sm()
                .children(rows)
                .into_any_element(),
        )
    }
    fn thumbnails(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let attachments = self
            .model
            .read(cx)
            .store
            .drafts
            .get(&self.spec.key)
            .map(|d| d.attachments.clone())
            .unwrap_or_default();
        if attachments.is_empty() {
            return None;
        }
        let remove = self.model.read(cx).store.tr("composer.removeAttachment");
        let edge = theme::color(cx, "border").opacity(0.8);
        let children: Vec<AnyElement> = attachments
            .iter()
            .map(|attachment| {
                let image = self.preview(attachment.id, &attachment.mime_type, cx);
                let uploading = attachment.reference.is_none();
                let id = attachment.id;
                let key = self.spec.key.clone();
                let model = self.model.clone();
                let tile = div()
                    .size(dp(64.))
                    .overflow_hidden()
                    .rounded(dp(8.))
                    .border_1()
                    .border_color(edge)
                    .bg(theme::color(cx, "background"))
                    .when(uploading, |d| d.opacity(0.6))
                    .when_some(image, |d, image| {
                        let (model, shown) = (self.model.clone(), image.clone());
                        d.child(
                            div()
                                .id(("expand-image", id))
                                .size_full()
                                .cursor_pointer()
                                // A picture keeps its own proportions unless told otherwise.
                                .child(
                                    img(image)
                                        .size(dp(62.))
                                        .aspect_square()
                                        .rounded(dp(7.))
                                        .object_fit(ObjectFit::Cover),
                                )
                                .on_click(move |_, _, cx| {
                                    lightbox::show(&model, shown.clone(), None, cx)
                                }),
                        )
                    });
                div()
                    .relative()
                    .child(tile)
                    .when(uploading, |d| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(widgets::spinner().small()),
                        )
                    })
                    .child(div().absolute().top(dp(4.)).right(dp(4.)).child(
                        remove_image(id, remove, cx).on_click(move |_, _, cx| {
                            let key = key.clone();
                            model.update(cx, |model, cx| {
                                model.act(cx, |store| store.remove_attachment(&key, id))
                            });
                        }),
                    ))
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(dp(8.))
                .px(dp(12.))
                .pt(dp(12.))
                .children(children)
                .into_any_element(),
        )
    }
}

/// The dark square that takes a picture off the message.
fn remove_image(id: u64, label: &str, cx: &App) -> Button {
    let shade = black().opacity(0.8);
    let style = ButtonCustomVariant::new(cx)
        .foreground(white())
        .hover(shade)
        .active(shade);
    Button::new(("remove-image", id))
        .custom(style)
        .with_size(Size::XSmall)
        .rounded(ButtonRounded::Size(px(6.)))
        .icon(widgets::lucide("x"))
        .bg(black().opacity(0.65))
        .border_1()
        .border_color(white().opacity(0.2))
        .shadow_sm()
        .tooltip(label.to_owned())
}
/// The web's round red stop button with a white square.
fn stop_button(id: &'static str, label: impl Into<SharedString>, cx: &App) -> Button {
    let red = theme::color(cx, "error");
    let style = ButtonCustomVariant::new(cx)
        .foreground(white())
        .hover(red)
        .active(red);
    Button::new(id)
        .custom(style)
        .with_size(Size::Medium)
        .rounded(ButtonRounded::Size(px(999.)))
        .icon(Icon::default().path("stop.svg"))
        .bg(red.opacity(0.9))
        .tooltip(label.into())
}

/// The web's round send button, grey until there is something to send.
fn send_button(enabled: bool, cx: &App) -> Button {
    Button::new("send")
        .primary()
        .with_size(Size::Medium)
        .rounded(ButtonRounded::Size(px(999.)))
        .icon(Icon::default().path("send.svg"))
        .disabled(!enabled)
        .when(!enabled, |b| {
            b.bg(theme::color(cx, "foreground").opacity(0.12))
                .text_color(theme::color(cx, "mutedForeground"))
        })
}

/// Where attached files go.
struct Target {
    key: String,
    cwd: String,
    agent_name: String,
    takes_images: bool,
}

fn attach_images(
    model: &Entity<Model>,
    target: &Target,
    images: Vec<(String, u64, AttachmentSource)>,
    cx: &mut App,
) {
    if images.is_empty() {
        return;
    }
    model.update(cx, |model, cx| {
        model.act(cx, |store| {
            if !target.takes_images {
                let message = store.trv("composer.noImages", &[("agent", &target.agent_name)]);
                store.toast_error(message);
                return;
            }
            let mut total: u64 = store
                .drafts
                .get(&target.key)
                .map_or(0, |d| d.attachments.iter().map(|a| a.size).sum());
            let mut kept = Vec::new();
            let mut over = false;
            for (mime, size, source) in images {
                if size > IMAGE_LIMIT || total + size > MESSAGE_LIMIT {
                    over = true;
                    continue;
                }
                total += size;
                kept.push((mime, size, source));
            }
            if over {
                let message = store.tr("composer.imageTooLarge");
                store.toast_error(message);
            }
            if !kept.is_empty() {
                store.attach_images(&target.key, kept);
            }
        })
    });
}

fn attach_paths(
    model: &Entity<Model>,
    target: &Target,
    paths: Vec<std::path::PathBuf>,
    cx: &mut App,
) {
    let mut images = Vec::new();
    let mut mentions = Vec::new();
    let store = &model.read(cx).store;
    // Another machine cannot read a path of this one, so only images reach it.
    let host = store.host.as_ref().map(|_| {
        store
            .shown_host_name()
            .map_or_else(String::new, str::to_owned)
    });
    // The system sometimes hands over a path cut short; the agent would only fail to find it.
    let (paths, missing): (Vec<_>, Vec<_>) = paths
        .into_iter()
        .partition(|path| path.symlink_metadata().is_ok());
    let missing = missing.first().map(|path| {
        let path = reveal_hidden(&path.to_string_lossy()).into_owned();
        store.trv("composer.fileMissing", &[("path", &path)])
    });
    if let Some(text) = missing {
        model.update(cx, |model, cx| {
            model.act(cx, |store| store.toast_error(text))
        });
    }
    for path in paths {
        match mime_of(&path).filter(|_| target.takes_images) {
            Some(mime) => {
                let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                images.push((mime.to_owned(), size, AttachmentSource::Path(path)));
            }
            None => mentions.push(path.to_string_lossy().into_owned()),
        }
    }
    attach_images(model, target, images, cx);
    if mentions.is_empty() {
        return;
    }
    if let Some(host) = host {
        let other = mentions
            .iter()
            .any(|path| mime_of(std::path::Path::new(path)).is_none());
        model.update(cx, |model, cx| {
            model.act(cx, |store| {
                if other {
                    let text = store.trv("composer.filesOtherHost", &[("host", &host)]);
                    store.toast_info(text);
                } else {
                    store.toast_error(store.tr("composer.imageUpload"));
                }
            })
        });
        return;
    }
    model.update(cx, |model, cx| {
        model.act(cx, |store| {
            store.update_draft(&target.key, |draft| {
                for path in mentions {
                    let path = relative_to_cwd(&path, &target.cwd);
                    if !draft.text.is_empty() && !draft.text.ends_with(char::is_whitespace) {
                        draft.text.push(' ');
                    }
                    draft.text.push('@');
                    draft.text.push_str(&path);
                    draft.text.push(' ');
                    if !draft.mentioned.contains(&path) {
                        draft.mentioned.push(path);
                    }
                }
            })
        })
    });
}

fn remember_option(
    store: &mut verre_client::Store,
    thread_id: &str,
    option: &ConfigOption,
    value: &str,
) {
    use verre_client::prefs::{OptionChange, remember_agent_option};
    let Some(summary) = store.threads.get(thread_id) else {
        return;
    };
    let agent_id = summary.agent_id.clone();
    let cwd = summary.cwd.clone().filter(|cwd| {
        !verre_client::sidebar::is_scratch_or_temp(cwd)
            && !verre_client::sidebar::is_quick_chat_folder(
                cwd,
                &store.projects,
                store.app.as_ref(),
            )
    });
    let active_model = store.open.get(thread_id).and_then(|t| {
        t.options
            .iter()
            .find(|o| o.category == ConfigCategory::Model)
            .map(|o| o.current_value.clone())
    });
    let agent_options = remember_agent_option(
        &store.prefs,
        OptionChange {
            agent_id: &agent_id,
            cwd: cwd.as_deref(),
            option,
            value,
            default_value: None,
            active_model: active_model.as_deref(),
            scope: store.ui.bypass_memory_scope,
        },
    );
    store.save_pref("agentOptions", agent_options, true);
}

/// How much room a setting's trigger may take.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    /// In the composer row, truncating its label.
    Row,
    /// Too narrow for a label.
    Icon,
    /// In More options, where the value may take the whole row.
    Full,
}

fn current_choice(option: &ConfigOption, locale: &str) -> Option<Choice> {
    choices(option, locale)
        .into_iter()
        .find(|c| c.value == option.current_value)
}

/// The button that names a setting's value. `default` marks a safe mode changed from it.
fn option_trigger(
    id: impl Into<ElementId>,
    option: &ConfigOption,
    locale: &str,
    default: Option<&str>,
    shape: Shape,
    cx: &App,
) -> Button {
    let current = current_choice(option, locale);
    let name = option_text(locale, &option.name);
    let danger = current.as_ref().is_some_and(|c| c.danger);
    let label = current
        .as_ref()
        .filter(|_| !danger || !is_switch(option))
        .map_or_else(|| name.clone(), |c| c.label.clone());
    let emphasized = !danger
        && option.category == ConfigCategory::Mode
        && default.is_some_and(|d| d != option.current_value);
    let description = current
        .as_ref()
        .and_then(|c| c.description.clone())
        .or_else(|| {
            option
                .description
                .as_deref()
                .map(|d| option_text(locale, d))
        });
    let tooltip = match description {
        Some(description) => format!("{name}: {label} — {description}"),
        None => format!("{name}: {label}"),
    };
    let icon = if danger {
        Some("shield-off")
    } else if option.category == ConfigCategory::Model && shape != Shape::Icon {
        None
    } else {
        Some(match option.category {
            ConfigCategory::Model => "cpu",
            ConfigCategory::ThoughtLevel => "brain",
            ConfigCategory::Mode => "shield",
            ConfigCategory::Other => "sliders-horizontal",
        })
    };
    let muted = theme::color(cx, "mutedForeground");
    let foreground = theme::color(cx, "foreground");
    let tint = if danger {
        theme::color(cx, "warningForeground")
    } else if emphasized {
        foreground
    } else {
        muted
    };
    let text = if danger || emphasized {
        foreground
    } else {
        foreground.opacity(0.8)
    };
    let max = match (shape, option.category) {
        (Shape::Full, _) => 240.,
        (_, ConfigCategory::Model) => 208.,
        (_, ConfigCategory::ThoughtLevel) => 120.,
        _ => 160.,
    };
    let content = div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .min_w_0()
        .max_w(dp(max - 16.))
        .text_color(text)
        .children(icon.map(|icon| widgets::icon(icon, 14., tint)))
        .when(shape != Shape::Icon, |d| {
            d.child(div().min_w_0().truncate().child(label))
        })
        .child(widgets::icon("chevron-down", 12., muted));
    let button = Button::new(id.into())
        .ghost()
        .small()
        .h(dp(28.))
        .font_weight(FontWeight::MEDIUM)
        .child(content)
        .tooltip(tooltip);
    // Only the model gives up width; the others turn into icons instead.
    if shape == Shape::Row && option.category == ConfigCategory::Model {
        button.flex_shrink(1.).min_w(dp(88.))
    } else {
        button.flex_none()
    }
}

/// What a setting's button needs from the box it sits in. The box cannot be read while it
/// renders, so this is taken from it first.
#[derive(Clone)]
struct Pickers {
    composer: WeakEntity<Composer>,
    locale: &'static str,
    defaults: BTreeMap<String, String>,
    disabled: bool,
    open: Option<(String, Entity<Picker>)>,
}

/// A setting's button with its list.
fn option_picker(from: &Pickers, option: &ConfigOption, shape: Shape, cx: &App) -> AnyElement {
    let default = from.defaults.get(&option.id).map(String::as_str);
    let button = option_trigger(
        SharedString::from(format!("option:{}", option.id)),
        option,
        from.locale,
        default,
        shape,
        cx,
    )
    .disabled(from.disabled);
    let open = from
        .open
        .as_ref()
        .filter(|(id, _)| *id == option.id)
        .map(|(_, picker)| picker.clone());
    let entity = from.composer.clone();
    let id = option.id.clone();
    let shrinks = shape == Shape::Row && option.category == ConfigCategory::Model;
    Popover::new(SharedString::from(format!("picker:{}", option.id)))
        .anchor(Anchor::BottomLeft)
        .p_0()
        .trigger(widgets::invocable(button))
        .when(shrinks, |p| {
            p.trigger_style(StyleRefinement::default().min_w_0().flex_shrink(1.))
                .min_w_0()
                .flex_shrink(1.)
        })
        .open(open.is_some())
        .on_open_change(move |open, window, cx| {
            let _ = entity.update(cx, |this, cx| this.toggle_picker(&id, *open, window, cx));
        })
        .when_some(open, |p, picker| {
            let focus = picker.read(cx).focus.clone();
            p.track_focus(&focus).content(move |_, _, _| picker.clone())
        })
        .into_any_element()
}
fn queued_line(content: &[ContentBlock]) -> String {
    let parts: Vec<String> = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.split_whitespace().collect::<Vec<_>>().join(" "),
            ContentBlock::Image { .. } => "[Image]".into(),
            ContentBlock::File { path, name } => {
                format!(
                    "@{}",
                    name.clone().unwrap_or_else(|| basename(path).to_owned())
                )
            }
        })
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        "…".into()
    } else {
        parts.join(" ")
    }
}

fn mime_of(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn placeholder(model: &Model, spec: &Spec) -> String {
    let store = &model.store;
    // A new thread asks for a message even while no agent can take it, as on the web.
    let key = match spec.thread {
        None => "composer.placeholderNew",
        Some(_) if spec.read_only => return store.tr("composer.readOnly").to_owned(),
        Some(_) => "composer.placeholder",
    };
    store.trv(key, &[("agent", &spec.agent_name)])
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The box grows up to 40% of the window, then scrolls inside.
        let line = f32::from(window.rem_size()) * 1.42;
        let max_rows = ((f32::from(window.viewport_size().height) * 0.4 / line) as usize).max(1);
        if max_rows != self.max_rows {
            self.max_rows = max_rows;
            self.input
                .update(cx, |input, cx| input.set_auto_grow(1, max_rows, cx));
        }
        let (primary, rest) = partition(&self.spec.options);
        let primary: Vec<ConfigOption> = primary.into_iter().cloned().collect();
        let rest: Vec<ConfigOption> = rest.into_iter().cloned().collect();
        let store = &self.model.read(cx).store;
        let running = self
            .spec
            .thread
            .as_ref()
            .and_then(|id| store.threads.get(id))
            .is_some_and(|t| {
                matches!(
                    t.status,
                    ThreadStatus::Running | ThreadStatus::AwaitingInput
                )
            });
        let mid_turn = store
            .agents
            .iter()
            .any(|a| a.id == self.spec.agent_id && a.capabilities.mid_turn_input);
        let send_label = self.spec.blocked.clone().unwrap_or_else(|| {
            store
                .tr(if !running {
                    "composer.send"
                } else if mid_turn {
                    "composer.steer"
                } else {
                    "composer.queue"
                })
                .to_owned()
        });
        let after_voice = store.tr("voice.sendsAfter").to_owned();
        let stop_label = store.tr(match store.stopping.get(&self.spec.key) {
            Some(Stop::Asked) => "composer.stopping",
            Some(Stop::Stuck) => "composer.forceStop",
            None => "composer.stop",
        });
        let stopping = store.stopping.get(&self.spec.key) == Some(&Stop::Asked);
        let take_back = store.tr("composer.cancelSend");
        let sending = store.is_sending(&self.spec.key);
        let cancellable = store.outgoing.get(&self.spec.key).is_some_and(|o| {
            o.stage != Stage::Delivered && store.connection == verre_client::store::Status::Open
        });
        let has_content = store
            .drafts
            .get(&self.spec.key)
            .is_some_and(|d| !d.text.trim().is_empty() || !d.attachments.is_empty());
        let can_send = self.can_send(cx);

        let entity = cx.entity();
        let pickers = self.pickers(cx);
        let fit = self.fit.clone();
        let has_extra = !rest.is_empty();
        let overflow: Vec<ConfigOption> = primary
            .iter()
            .enumerate()
            .filter(|(index, _)| fit.hidden.contains(index))
            .map(|(_, option)| option.clone())
            .chain(rest)
            .collect();
        // A setting that leaves the open menu, such as a mode switched to skip approvals, takes
        // the focus with it; the message box takes it over.
        if self.more_open
            && (overflow.is_empty()
                || self
                    .more_picked
                    .as_ref()
                    .is_some_and(|id| !overflow.iter().any(|o| o.id == *id)))
        {
            self.more_open = false;
            self.picker = None;
            let input = self.input.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |input, cx| input.focus(window, cx));
            });
        }
        let mut slots = div()
            .relative()
            .flex()
            .items_center()
            .gap(dp(2.))
            .flex_1()
            .min_w_0()
            .when(fit.wrap, |d| d.flex_wrap())
            .child(self.fit_probe(primary.clone(), has_extra, cx));
        for (index, option) in primary.iter().enumerate() {
            if fit.hidden.contains(&index) {
                continue;
            }
            let shape = if fit.icon_only.contains(&index) {
                Shape::Icon
            } else {
                Shape::Row
            };
            slots = slots.child(option_picker(&pickers, option, shape, cx));
        }
        if !overflow.is_empty() {
            slots = slots.child(self.more_button(overflow, cx));
        }
        let leading = self.leading.clone();
        let leading = leading.map_or_else(Vec::new, |leading| leading(window, cx));
        let toolbar = div()
            .flex()
            .items_center()
            .gap(dp(2.))
            .min_w_0()
            .child(self.add_menu(cx))
            .children(leading)
            .child(slots);
        let mut actions = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .children(self.voice());
        // Taking back a message not yet delivered uses the stop button's place, as on the web.
        if sending && cancellable {
            actions = actions.child(
                stop_button("take-back", take_back, cx).on_click(cx.listener(|this, _, _, cx| {
                    let key = this.spec.key.clone();
                    this.model.update(cx, |model, cx| {
                        model.act(cx, |store| store.cancel_send(&key))
                    });
                })),
            );
        } else if running {
            actions = actions.child(
                stop_button("stop", stop_label, cx)
                    .loading(stopping)
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            );
        }
        let dictating = !self.spec.read_only && self.voice.0.read(cx).busy();
        let waits = self.sends_after_voice;
        let send_label = if waits { after_voice } else { send_label };
        if !running || has_content || dictating {
            let ready = can_send || (dictating && self.spec.blocked.is_none() && !sending);
            actions = actions.child(
                send_button(ready, cx)
                    .loading(sending || waits)
                    .tooltip(send_label)
                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
            );
        }

        let paste_entity = entity.clone();
        let dark = theme::is_dark(cx);
        // Lit while something is dragged over the window.
        let outline = if cx.has_active_drag() {
            theme::color(cx, "ring")
        } else {
            theme::color(cx, "foreground").opacity(if dark { 0.06 } else { 0.08 })
        };
        let box_view = div()
            .flex()
            .flex_col()
            .rounded(dp(16.))
            .border_1()
            .border_color(outline)
            .bg(widgets::over_background(
                theme::color(cx, if dark { "surfaceRaised" } else { "card" }).opacity(0.9),
                cx,
            ))
            .shadow(widgets::composer_shadow(cx))
            .children(self.thumbnails(cx))
            .child(
                div().min_h(dp(42.)).px(dp(6.)).pt(dp(4.)).child(
                    // Read-only, not disabled: a draft left in a finished conversation can
                    // still be copied out.
                    Textarea::new(&self.input)
                        // A row would bring back the width probe that `rows::column` avoids.
                        .flex_col()
                        .appearance(false)
                        .bordered(false)
                        .line_height(relative(1.625))
                        .readonly(self.spec.read_only)
                        .when(self.spec.read_only, |input| {
                            input.text_color(theme::color(cx, "mutedForeground"))
                        })
                        .on_paste(move |item, _, cx| {
                            paste_entity.update(cx, |this, cx| this.paste(item, cx))
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .gap(dp(6.))
                    .px(dp(8.))
                    .pt(dp(2.))
                    .pb(dp(8.))
                    .child(toolbar.flex_1())
                    .child(actions),
            );

        div()
            .key_context("Composer")
            .relative()
            .flex()
            .flex_col()
            .gap(dp(6.))
            // Alt+Enter is no input action; it adds a line like Shift+Enter does.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                if key.key == "enter"
                    && key.modifiers.alt
                    && !key.modifiers.control
                    && !key.modifiers.platform
                    && this.typing(window, cx)
                    && this.menu.as_ref().is_none_or(|m| m.rows.is_empty())
                    && this.model.read(cx).store.ui.send_key == SendKey::Enter
                {
                    this.input
                        .update(cx, |input, cx| input.insert("\n", window, cx));
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                // Popups opened from the box are its descendants; their keys are theirs.
                // A key that is still composing belongs to the input method.
                if !this.typing(window, cx) || this.input.read(cx).is_composing() {
                    return;
                }
                if this.menu.as_ref().is_some_and(|m| !m.rows.is_empty()) {
                    let selected = this.menu.as_ref().map_or(0, |m| m.selected);
                    this.accept(selected, window, cx);
                    cx.stop_propagation();
                    return;
                }
                let modifiers = window.modifiers();
                let platform = action.secondary;
                let other = modifiers.alt;
                let draft = this.input.read(cx).value().to_string();
                let pref = this.model.read(cx).store.ui.send_key;
                if enter_sends(pref, platform, other, action.shift, &draft) {
                    this.send(window, cx);
                    cx.stop_propagation();
                } else if action.secondary {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if this.typing(window, cx) && this.move_selection(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if this.typing(window, cx) && this.move_selection(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if !this.typing(window, cx) {
                    return;
                }
                if this.menu.as_ref().is_some_and(|m| !m.rows.is_empty()) {
                    let selected = this.menu.as_ref().map_or(0, |m| m.selected);
                    this.accept(selected, window, cx);
                } else {
                    // As in a browser, Tab leaves the box instead of indenting.
                    window.focus_next(cx);
                }
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                if this.typing(window, cx) && this.menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .children(self.queue(cx))
            .children(self.warnings(cx))
            .child(box_view)
            .children(self.menu_view(cx))
    }
}
