use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use verre_proto::TokenUsage;

use crate::{
    session::{add_tokens, token_usage},
    string,
};

#[derive(Clone, Default)]
pub(crate) struct Windows {
    live: Option<(String, u64)>,
    reported: HashMap<String, u64>,
    configured: Option<u64>,
    compact: BTreeMap<String, u64>,
}

impl Windows {
    pub(crate) fn new(configured: Option<u64>, compact: BTreeMap<String, u64>) -> Self {
        Self {
            configured,
            compact,
            ..Self::default()
        }
    }

    fn resolve(
        &mut self,
        model: Option<&str>,
        reported: Option<u64>,
        input: Option<u64>,
    ) -> Option<u64> {
        let Some(name) = model else {
            return reported.or(self.configured);
        };
        if let Some(window) = reported {
            self.reported.insert(name.to_owned(), window);
        }
        if let Some((_, window)) = self.live.as_ref().filter(|(model, _)| model == name) {
            return Some(*window);
        }
        let capacity = self
            .reported
            .get(name)
            .copied()
            .or_else(|| default_context_window(name, input))
            .or(self.configured);
        capacity
            .into_iter()
            .chain(self.compact.get(name).copied())
            .min()
    }
}

#[derive(Default)]
pub(crate) struct Context {
    pub(crate) windows: Windows,
    pub(crate) last: Option<TokenUsage>,
    model: Option<String>,
    stream: Option<(String, Value)>,
}

impl Context {
    pub(crate) fn summary(&mut self, reply: &Value, mut last: TokenUsage) -> Option<TokenUsage> {
        let model = string(reply, "model").filter(|m| !m.trim().is_empty())?;
        let window = reply["maxTokens"].as_u64().filter(|n| *n > 0)?;
        let used = reply["totalTokens"].as_u64()?;
        self.windows.live = Some((model.to_owned(), window));
        last.context_used = Some(used);
        last.context_window = Some(window);
        if let Some(request) = &mut self.last {
            request.context_used = Some(used);
            request.context_window = Some(window);
        }
        Some(last)
    }

    pub(crate) fn compacted(&mut self, row: &Value) -> Option<u64> {
        let metadata = row
            .get("compact_metadata")
            .or_else(|| row.get("compactMetadata"))?;
        let used = metadata["post_tokens"]
            .as_u64()
            .or_else(|| metadata["postTokens"].as_u64())?;
        if let Some(last) = &mut self.last {
            last.context_used = Some(used);
        }
        Some(used)
    }

    pub(crate) fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    pub(crate) fn stream(&mut self, event: &Value) -> Option<TokenUsage> {
        match string(event, "type") {
            Some("message_start") => {
                let message = &event["message"];
                self.stream = string(message, "model")
                    .filter(|name| !name.starts_with('<'))
                    .map(|name| (name.to_owned(), message["usage"].clone()));
                None
            }
            Some("message_delta") => {
                let (model, raw) = self.stream.as_mut()?;
                let delta = &event["usage"];
                if token_usage(delta) == TokenUsage::default() {
                    return None;
                }
                if !raw.is_object() {
                    *raw = Value::Object(Default::default());
                }
                for (key, value) in delta.as_object()? {
                    if value.is_u64() {
                        raw[key] = value.clone();
                    }
                }
                let (name, usage, window) = (model.clone(), token_usage(raw), context_window(raw));
                Some(self.record(Some(&name), usage, window))
            }
            Some("message_stop") => {
                self.stream = None;
                None
            }
            _ => None,
        }
    }

    pub(crate) fn assistant(&mut self, row: &Value, main: bool) -> Option<TokenUsage> {
        let message = &row["message"];
        let model = string(message, "model");
        if row["isSynthetic"] == true || model.is_some_and(|name| name.starts_with('<')) {
            return None;
        }
        let raw = &message["usage"];
        let usage = token_usage(raw);
        if usage == TokenUsage::default() {
            return None;
        }
        if !main {
            return Some(usage);
        }
        let explicit = [raw, message, row].into_iter().find_map(context_window);
        Some(self.record(model, usage, explicit))
    }

    fn record(
        &mut self,
        model: Option<&str>,
        mut usage: TokenUsage,
        explicit: Option<u64>,
    ) -> TokenUsage {
        self.model = model.map(str::to_owned);
        usage.context_used = add_tokens(usage.input, usage.output);
        usage.context_window = self.windows.resolve(model, explicit, usage.input);
        self.last = Some(usage.clone());
        usage
    }

    pub(crate) fn result(&mut self, row: &Value) {
        self.stream = None;
        let model = self.model.as_deref();
        let window = context_window(row)
            .or_else(|| context_window(&row["usage"]))
            .or_else(|| context_window(&row["modelUsage"][model?]));
        if let (Some(last), Some(window)) = (&mut self.last, window) {
            last.context_window = self.windows.resolve(model, Some(window), last.input);
        }
    }
}

fn context_window(value: &Value) -> Option<u64> {
    ["contextWindow", "context_window"]
        .into_iter()
        .find_map(|key| value[key].as_u64().filter(|window| *window > 0))
}

fn default_context_window(model: &str, input: Option<u64>) -> Option<u64> {
    match model {
        "claude-opus-4-6" | "claude-sonnet-4-6" => {
            Some(if input.is_some_and(|input| input > 200_000) {
                1_000_000
            } else {
                200_000
            })
        }
        "claude-opus-4-6[1m]"
        | "claude-sonnet-4-6[1m]"
        | "claude-opus-4-7"
        | "claude-opus-4-8"
        | "claude-opus-5"
        | "claude-opus-5-5"
        | "claude-sonnet-5"
        | "claude-sonnet-5-5"
        | "claude-haiku-5-5"
        | "claude-fable-5-2" => Some(1_000_000),
        "claude-opus-4-5-20251101" | "claude-sonnet-4-5-20250929" | "claude-haiku-4-5-20251001" => {
            Some(200_000)
        }
        _ => None,
    }
}
