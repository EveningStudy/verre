//! Opening threads, keeping them while views show them, paging history, tool bodies and find.

use std::collections::{HashMap, HashSet};

use serde_json::json;
use verre_proto::{
    rpc::{ThreadItemResult, ThreadItemsResult, ThreadOpenResult},
    Item, ItemKind,
};

use super::{sort_items, Find, HistoryPage, OpenThread, Store};
use crate::{timeline, transport::RequestError};

/// Items per history request. Tool bodies stay behind (`collapsed`), so a page is small.
pub(super) const HISTORY_PAGE: u32 = 500;
/// Loaded items per thread. Past the limit older pages open a detached window over history.
pub(super) const MAX_LOADED: usize = 4000;
pub(super) const MAX_WINDOW: usize = MAX_LOADED - HISTORY_PAGE as usize;
/// Tool bodies read at once. The core refuses requests past its limit per connection.
const TOOL_BODY_READS: usize = 4;

#[derive(Default)]
pub(super) struct Opening {
    /// Each `threads.open` gets a generation; a late answer to an older request is dropped.
    generations: HashMap<String, u64>,
    in_flight: HashMap<String, u64>,
    /// Views left while the thread was still loading; close its subscription once it lands.
    close_after: HashSet<String>,
    /// Views holding each thread open.
    refs: HashMap<String, u32>,
    released: HashSet<String>,
    /// Non-forced opens waiting for the initial lists.
    waiting: Vec<(String, u64)>,
    /// Tool bodies being read, and whether the call changed since it was asked for.
    tool_bodies: HashMap<(String, String), bool>,
    failed_bodies: HashMap<(String, String), String>,
    /// The thread reopened at launch until it has loaded once.
    pub(super) resumed: Option<String>,
}

impl Opening {
    pub(super) fn is_opening(&self, thread_id: &str) -> bool {
        self.in_flight.contains_key(thread_id)
    }

    fn generation(&self, thread_id: &str) -> u64 {
        self.generations.get(thread_id).copied().unwrap_or(0)
    }

    /// A new state of a call arrived: a body asked for before it is already out of date.
    fn body_changed(&mut self, thread_id: &str, item_id: &str) {
        let key = (thread_id.to_owned(), item_id.to_owned());
        if let Some(changed) = self.tool_bodies.get_mut(&key) {
            *changed = true;
        }
    }

    fn bump(&mut self, thread_id: &str) -> u64 {
        let generation = self.generations.entry(thread_id.to_owned()).or_default();
        *generation += 1;
        *generation
    }
}

/// Whether a tool call was sent without its body.
pub fn is_collapsed(item: &Item) -> bool {
    matches!(&item.kind, ItemKind::ToolCall(call) if timeline::omitted(call))
}

/// Keeps the body `last` had while the one of `item` is read, so an open row does not blink.
fn keep_body(item: &mut Item, last: &Item) {
    if let (ItemKind::ToolCall(call), ItemKind::ToolCall(last)) = (&mut item.kind, &last.kind) {
        timeline::keep_body(call, last);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paged {
    Loaded,
    Failed,
    Skipped,
}

impl Store {
    pub fn is_opening(&self, thread_id: &str) -> bool {
        self.opening.is_opening(thread_id)
    }

    /// The sign-in the thread waited for is done; a failed open is tried again.
    pub fn signed_in(&mut self, thread_id: &str) {
        self.sign_in_required.remove(thread_id);
        if self.open_errors.contains_key(thread_id) {
            self.open_thread(thread_id, false);
        }
        self.touch();
    }

    pub fn open_thread(&mut self, thread_id: &str, force: bool) {
        if !force && (self.open.contains_key(thread_id) || self.opening.is_opening(thread_id)) {
            return;
        }
        let generation = self.opening.bump(thread_id);
        self.open_errors.remove(thread_id);
        self.opening
            .in_flight
            .insert(thread_id.to_owned(), generation);
        self.touch();
        if !force && !self.lists.initial_done && !self.threads_loaded {
            self.opening
                .waiting
                .push((thread_id.to_owned(), generation));
            return;
        }
        self.send_open(thread_id.to_owned(), generation);
    }

    pub(super) fn resume_waiting_opens(&mut self) {
        for (thread_id, generation) in std::mem::take(&mut self.opening.waiting) {
            if self.opening.generation(&thread_id) != generation {
                continue;
            }
            if self.opening.close_after.remove(&thread_id) {
                self.opening.in_flight.remove(&thread_id);
                continue;
            }
            self.send_open(thread_id, generation);
        }
    }

    fn send_open(&mut self, thread_id: String, generation: u64) {
        let params = json!({"threadId": thread_id, "limit": 200, "collapsed": true});
        self.call::<ThreadOpenResult>("threads.open", params, move |store, result| {
            let current = store.opening.generation(&thread_id) == generation;
            if store.opening.in_flight.get(&thread_id) == Some(&generation) {
                store.opening.in_flight.remove(&thread_id);
            }
            match result {
                Ok(result) => {
                    if current {
                        store.opened_thread(thread_id, result);
                    }
                }
                Err(error) => {
                    if current && store.abandon_resume(&thread_id, &error) {
                        return;
                    }
                    if !error.is_disconnected() {
                        store.toast_error(error.message.clone());
                    }
                    if current {
                        store.open_errors.insert(thread_id, error);
                    }
                }
            }
        });
    }

    fn opened_thread(&mut self, thread_id: String, result: ThreadOpenResult) {
        if self.opening.resumed.as_deref() == Some(thread_id.as_str()) {
            self.opening.resumed = None;
        }
        if self.opening.close_after.remove(&thread_id) {
            self.send_quietly("threads.close", json!({ "threadId": thread_id }));
            return;
        }
        let previous = self.open.remove(&thread_id);
        self.install_snapshot(thread_id, result, previous, 0);
    }

    /// Replaces a thread with a fresh snapshot, keeping what only the client knows.
    fn install_snapshot(
        &mut self,
        thread_id: String,
        result: ThreadOpenResult,
        previous: Option<OpenThread>,
        scroll: u64,
    ) {
        let (known, scroll_signal, side_answers, revision, options_revision) =
            previous.map_or((Vec::new(), 0, Vec::new(), 0, 0), |previous| {
                (
                    previous.items,
                    previous.scroll_signal,
                    previous.side_answers,
                    previous.revision,
                    previous.options_revision,
                )
            });
        let side_answers = if result.side_answers.is_empty() {
            side_answers
        } else {
            result.side_answers
        };
        let mut items = result.items;
        sort_items(&mut items);
        let known: HashMap<&str, &Item> = known.iter().map(|i| (i.id.as_str(), i)).collect();
        for item in items.iter_mut().filter(|item| is_collapsed(item)) {
            if let Some(last) = known.get(item.id.as_str()) {
                keep_body(item, last);
            }
            self.opening.body_changed(&thread_id, &item.id);
        }
        let summary = result.thread;
        let child_count = summary.child_count;
        self.threads.insert(thread_id.clone(), summary.clone());
        self.open.insert(
            thread_id.clone(),
            OpenThread {
                summary,
                items,
                has_more: result.has_more,
                seq: result.seq,
                options: result.options,
                commands: result.commands,
                usage: result.usage,
                queue: result.queue,
                steering: result.steering,
                side_answers,
                scroll_signal: scroll_signal + scroll,
                loading_older: false,
                loading_newer: false,
                history: None,
                revision: revision + 1,
                options_revision: options_revision + 1,
            },
        );
        if self.route.thread() == Some(thread_id.as_str()) {
            self.remember_route();
        }
        self.forget_missing_children(&thread_id);
        if child_count > 0 {
            self.load_children(&thread_id);
        } else {
            let items = self.open[&thread_id].items.clone();
            self.sync_missing_children(&thread_id, &items, None, None);
        }
        self.touch();
    }

    /// Applies the snapshot a rollback returned.
    pub(super) fn apply_snapshot(&mut self, thread_id: &str, result: ThreadOpenResult) {
        self.opening.bump(thread_id);
        self.opening.in_flight.remove(thread_id);
        let previous = self.open.remove(thread_id);
        self.install_snapshot(thread_id.to_owned(), result, previous, 1);
    }

    /// A thread reopened at launch that no longer exists gives way to the start page silently.
    fn abandon_resume(&mut self, thread_id: &str, error: &RequestError) -> bool {
        if self.opening.resumed.as_deref() != Some(thread_id)
            || !error.is(verre_proto::rpc::ErrorCode::NotFound)
        {
            return false;
        }
        self.opening.resumed = None;
        if self.route.thread() == Some(thread_id) {
            self.navigate(super::Route::Empty, true);
        }
        true
    }

    /// Keeps a thread open while at least one view shows it.
    pub fn retain(&mut self, thread_id: &str) {
        *self.opening.refs.entry(thread_id.to_owned()).or_default() += 1;
        self.opening.released.remove(thread_id);
        self.opening.close_after.remove(thread_id);
        self.open_thread(thread_id, false);
    }

    pub fn release(&mut self, thread_id: &str) {
        if let Some(count) = self.opening.refs.get_mut(thread_id) {
            *count -= 1;
            if *count == 0 {
                self.opening.refs.remove(thread_id);
                self.opening.released.insert(thread_id.to_owned());
            }
        }
    }

    pub(super) fn close_released(&mut self) {
        for id in std::mem::take(&mut self.opening.released) {
            if !self.opening.refs.contains_key(&id) {
                self.close_thread(&id);
            }
        }
    }

    pub(super) fn viewed(&self, thread_id: &str) -> bool {
        self.opening.refs.contains_key(thread_id)
    }

    pub fn close_thread(&mut self, thread_id: &str) {
        if self.opening.is_opening(thread_id) {
            self.opening.close_after.insert(thread_id.to_owned());
            // A forced reopen may leave a copy that would no longer receive events.
            self.open.remove(thread_id);
            return;
        }
        if self.open.remove(thread_id).is_none() {
            return;
        }
        self.forget_missing_children(thread_id);
        self.send_quietly("threads.close", json!({ "threadId": thread_id }));
        self.touch();
    }

    // --- history --------------------------------------------------------------------------------

    fn patch_open(&mut self, thread_id: &str, patch: impl FnOnce(&mut OpenThread)) {
        if let Some(thread) = self.open.get_mut(thread_id) {
            patch(thread);
            thread.revision += 1;
            self.touch();
        }
    }

    /// Fetches the previous page. `wanted` says whether the reader still wants history that would
    /// push the latest items out; `keep_latest` refuses that altogether.
    pub fn load_older(
        &mut self,
        thread_id: &str,
        wanted: impl Fn() -> bool + 'static,
        keep_latest: bool,
        then: impl FnOnce(&mut Store, Paged) + 'static,
    ) {
        let Some(thread) = self.open.get_mut(thread_id) else {
            return then(self, Paged::Skipped);
        };
        let detached = thread.history.is_some();
        let (items, has_more) = thread.timeline();
        let before = items.first().map_or(u64::MAX >> 11, |item| item.ordinal);
        if thread.loading_newer || !has_more || thread.loading_older || (keep_latest && detached) {
            return then(self, Paged::Skipped);
        }
        thread.loading_older = true;
        thread.revision += 1;
        self.touch();
        let generation = self.opening.generation(thread_id);
        let params = json!({"threadId": thread_id, "before": before, "limit": HISTORY_PAGE, "collapsed": true});
        let thread_id = thread_id.to_owned();
        self.call::<ThreadItemsResult>("threads.items", params, move |store, result| {
            if store.opening.generation(&thread_id) != generation {
                return then(store, Paged::Skipped);
            }
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    store.patch_open(&thread_id, |thread| thread.loading_older = false);
                    if !wanted() {
                        return then(store, Paged::Skipped);
                    }
                    store.toast_error(error.message);
                    return then(store, Paged::Failed);
                }
            };
            let Some(latest) = store.open.get(&thread_id) else {
                return then(store, Paged::Skipped);
            };
            let evicts =
                latest.history.is_some() || latest.items.len() + result.items.len() > MAX_LOADED;
            if evicts && !wanted() {
                store.patch_open(&thread_id, |thread| thread.loading_older = false);
                return then(store, Paged::Skipped);
            }
            let new_items = result.items.clone();
            store.patch_open(&thread_id, |current| {
                current.loading_older = false;
                if current.history.is_some() != detached {
                    return;
                }
                let base = current
                    .history
                    .as_ref()
                    .map_or(&current.items, |history| &history.items);
                if base.first().map(|item| item.ordinal) != Some(before) {
                    return;
                }
                let known: HashSet<&str> = base.iter().map(|item| item.id.as_str()).collect();
                let mut items: Vec<Item> = result
                    .items
                    .into_iter()
                    .filter(|item| !known.contains(item.id.as_str()))
                    .collect();
                items.extend(base.iter().cloned());
                if detached || items.len() > MAX_LOADED {
                    if keep_latest {
                        return;
                    }
                    items.truncate(MAX_WINDOW);
                    let Some(last) = items.last().map(|item| item.ordinal) else {
                        return;
                    };
                    if !detached {
                        current.items.retain(|item| item.ordinal > last);
                    }
                    current.has_more = true;
                    current.history = Some(HistoryPage {
                        items,
                        has_more: result.has_more,
                    });
                } else {
                    current.items = items;
                    current.has_more = result.has_more;
                }
            });
            store.sync_missing_children(&thread_id, &new_items, None, None);
            then(store, Paged::Loaded);
        });
    }

    pub fn follow_latest(&mut self, thread_id: &str) {
        self.patch_open(thread_id, |thread| {
            thread.history = None;
            thread.loading_newer = false;
        });
    }

    /// Reads forward from the history window towards the live tail.
    pub fn load_newer(&mut self, thread_id: &str, then: impl FnOnce(&mut Store, Paged) + 'static) {
        let Some(thread) = self.open.get_mut(thread_id) else {
            return then(self, Paged::Skipped);
        };
        let Some(history) = &thread.history else {
            return then(self, Paged::Skipped);
        };
        if thread.loading_older || thread.loading_newer {
            return then(self, Paged::Skipped);
        }
        let (Some(after), Some(before)) = (
            history.items.last().map(|item| item.ordinal),
            thread.items.first().map(|item| item.ordinal),
        ) else {
            self.follow_latest(thread_id);
            return then(self, Paged::Skipped);
        };
        thread.loading_newer = true;
        thread.revision += 1;
        self.touch();
        let generation = self.opening.generation(thread_id);
        let params = json!({"threadId": thread_id, "before": before, "after": after, "limit": HISTORY_PAGE, "collapsed": true});
        let thread_id = thread_id.to_owned();
        self.call::<ThreadItemsResult>("threads.items", params, move |store, result| {
            if store.opening.generation(&thread_id) != generation {
                return then(store, Paged::Skipped);
            }
            let page = match result {
                Ok(page) => page,
                Err(error) => {
                    store.patch_open(&thread_id, |thread| thread.loading_newer = false);
                    store.toast_error(error.message);
                    return then(store, Paged::Failed);
                }
            };
            let unmoved = store.open.get(&thread_id).is_some_and(|latest| {
                latest
                    .history
                    .as_ref()
                    .and_then(|history| history.items.last())
                    .map(|item| item.ordinal)
                    == Some(after)
                    && latest.items.first().map(|item| item.ordinal) == Some(before)
            });
            if !unmoved {
                store.patch_open(&thread_id, |thread| thread.loading_newer = false);
                return then(store, Paged::Skipped);
            }
            let has_more = page.has_more;
            let mut appended = Vec::new();
            store.patch_open(&thread_id, |current| {
                current.loading_newer = false;
                let Some(window) = current.history.take() else {
                    return;
                };
                let known: HashSet<&str> =
                    window.items.iter().map(|item| item.id.as_str()).collect();
                appended = page
                    .items
                    .into_iter()
                    .filter(|item| !known.contains(item.id.as_str()))
                    .collect();
                let mut combined = window.items;
                combined.extend(appended.iter().cloned());
                if !has_more {
                    let tail: HashSet<String> =
                        current.items.iter().map(|item| item.id.clone()).collect();
                    combined.retain(|item| !tail.contains(&item.id));
                    combined.append(&mut current.items);
                    current.items = combined;
                    current.has_more = window.has_more;
                } else {
                    let overflow = combined.len().saturating_sub(MAX_WINDOW);
                    combined.drain(..overflow);
                    current.history = Some(HistoryPage {
                        items: combined,
                        has_more: window.has_more || overflow > 0,
                    });
                }
            });
            store.sync_missing_children(&thread_id, &appended, None, None);
            then(store, Paged::Loaded);
        });
    }

    /// Brings the message with this ordinal into the loaded items.
    pub fn load_through(
        &mut self,
        thread_id: &str,
        ordinal: u64,
        wanted: impl Fn() -> bool + 'static,
        then: impl FnOnce(&mut Store) + 'static,
    ) {
        let generation = self.opening.generation(thread_id);
        let Some(thread) = self.open.get(thread_id) else {
            return then(self);
        };
        if thread
            .history
            .as_ref()
            .is_some_and(|history| history.items.iter().any(|item| item.ordinal == ordinal))
        {
            return then(self);
        }
        let tail = thread.items.first().map(|item| item.ordinal);
        let Some(tail) = tail.filter(|tail| *tail > ordinal && thread.has_more) else {
            self.follow_latest(thread_id);
            return then(self);
        };
        let before = tail.min(ordinal + u64::from(HISTORY_PAGE) / 2 + 1);
        let thread_id = thread_id.to_owned();
        self.read_through(
            thread_id, ordinal, tail, before, generation, false, wanted, then,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn read_through(
        &mut self,
        thread_id: String,
        ordinal: u64,
        tail: u64,
        before: u64,
        generation: u64,
        retried: bool,
        wanted: impl Fn() -> bool + 'static,
        then: impl FnOnce(&mut Store) + 'static,
    ) {
        let params = json!({"threadId": thread_id, "before": before, "limit": HISTORY_PAGE, "collapsed": true});
        self.call::<ThreadItemsResult>("threads.items", params, move |store, result| {
            if !wanted() || store.opening.generation(&thread_id) != generation {
                return then(store);
            }
            let page = match result {
                Ok(page) => page,
                Err(error) => {
                    store.toast_error(error.message);
                    return then(store);
                }
            };
            let overshot = page
                .items
                .first()
                .is_some_and(|item| item.ordinal > ordinal);
            if !retried && overshot && page.has_more {
                let before = tail.min(ordinal + 1);
                return store.read_through(
                    thread_id, ordinal, tail, before, generation, true, wanted, then,
                );
            }
            if page.items.is_empty() {
                return then(store);
            }
            let items = page.items.clone();
            store.patch_open(&thread_id, |current| {
                if current.items.first().map(|item| item.ordinal) != Some(tail) {
                    return;
                }
                if before == tail && current.items.len() < MAX_WINDOW {
                    let known: HashSet<&str> =
                        current.items.iter().map(|item| item.id.as_str()).collect();
                    let mut merged: Vec<Item> = page
                        .items
                        .into_iter()
                        .filter(|item| !known.contains(item.id.as_str()))
                        .collect();
                    merged.append(&mut current.items);
                    current.items = merged;
                    current.has_more = page.has_more;
                    current.history = None;
                } else {
                    let keep = current.items.len().saturating_sub(200);
                    current.items.drain(..keep);
                    current.history = Some(HistoryPage {
                        items: page.items,
                        has_more: page.has_more,
                    });
                    current.has_more = true;
                }
            });
            store.sync_missing_children(&thread_id, &items, None, None);
            then(store);
        });
    }

    // --- tool bodies ----------------------------------------------------------------------------

    /// A call as it goes into the timeline, with the body it had until the new one is read.
    pub(super) fn arrived(&mut self, thread_id: &str, item: &Item) -> Item {
        let mut item = item.clone();
        if is_collapsed(&item) {
            self.opening.body_changed(thread_id, &item.id);
            let key = (thread_id.to_owned(), item.id.clone());
            self.opening.failed_bodies.remove(&key);
            let last = self.open.get(thread_id);
            if let Some(last) = last.and_then(|t| t.items.iter().rev().find(|i| i.id == item.id)) {
                keep_body(&mut item, last);
            }
        }
        item
    }

    /// Reads the first few of these collapsed calls in full. Call again with what is still
    /// collapsed as each arrives: reads under way are shared and the next ones take free places.
    pub fn load_tool_bodies(&mut self, thread_id: &str, item_ids: &[String]) {
        for item_id in item_ids.iter().take(TOOL_BODY_READS) {
            self.load_tool_body(thread_id, item_id);
        }
    }

    pub fn loading_tool_body(&self, thread_id: &str, item_id: &str) -> bool {
        self.opening
            .tool_bodies
            .contains_key(&(thread_id.to_owned(), item_id.to_owned()))
    }

    /// Why the last read of a collapsed call failed; it is not asked again until retried.
    pub fn tool_body_error(&self, thread_id: &str, item_id: &str) -> Option<&str> {
        self.opening
            .failed_bodies
            .get(&(thread_id.to_owned(), item_id.to_owned()))
            .map(String::as_str)
    }

    pub fn retry_tool_body(&mut self, thread_id: &str, item_id: &str) {
        let key = (thread_id.to_owned(), item_id.to_owned());
        self.opening.failed_bodies.remove(&key);
        self.load_tool_body(thread_id, item_id);
        self.touch();
    }

    /// Reads a call in full. One that changed meanwhile stays collapsed, so a view that still
    /// shows it asks again: a slow connection reads less often instead of falling behind.
    pub fn load_tool_body(&mut self, thread_id: &str, item_id: &str) {
        let key = (thread_id.to_owned(), item_id.to_owned());
        if self.opening.failed_bodies.contains_key(&key)
            || self.opening.tool_bodies.contains_key(&key)
        {
            return;
        }
        self.opening.tool_bodies.insert(key.clone(), false);
        let params = json!({"threadId": thread_id, "itemId": item_id});
        self.call::<ThreadItemResult>("threads.item", params, move |store, result| {
            let changed = store.opening.tool_bodies.remove(&key).unwrap_or(false);
            match result {
                Ok(result) => {
                    let (thread_id, item_id) = key;
                    store.patch_open(&thread_id, |thread| {
                        let fill = |items: &mut Vec<Item>| {
                            if let Some(current) = items
                                .iter_mut()
                                .find(|item| item.id == item_id && is_collapsed(item))
                            {
                                if changed {
                                    keep_body(current, &result.item);
                                } else {
                                    *current = result.item.clone();
                                }
                            }
                        };
                        fill(&mut thread.items);
                        if let Some(history) = &mut thread.history {
                            fill(&mut history.items);
                        }
                    });
                }
                Err(error) => {
                    store.opening.failed_bodies.insert(key, error.message);
                    store.touch();
                }
            }
        });
    }

    // --- find -----------------------------------------------------------------------------------

    pub fn open_find(&mut self, thread_id: &str, query: Option<String>, target: Option<String>) {
        let current = self.find.as_ref();
        let kept = current
            .filter(|find| find.thread_id == thread_id)
            .map(|find| find.query.clone())
            .unwrap_or_default();
        let focus = current.map_or(0, |find| find.focus) + 1;
        self.find = Some(Find {
            thread_id: thread_id.to_owned(),
            query: query.unwrap_or(kept),
            target,
            focus,
        });
        self.touch();
    }

    pub fn set_find_query(&mut self, query: String) {
        if let Some(find) = &mut self.find {
            find.query = query;
            find.target = None;
            self.touch();
        }
    }

    pub fn close_find(&mut self) {
        if self.find.take().is_some() {
            self.touch();
        }
    }
}
