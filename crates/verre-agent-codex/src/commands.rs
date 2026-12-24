//! Slash commands of Codex's own terminal UI that its app server offers as methods. Typing one
//! runs that method on the thread, as the terminal UI does, instead of sending the text.

use serde_json::{json, Value};
use verre_proto::{ContentBlock, SlashCommand};

pub(crate) enum Command {
    /// `thread/compact/start`: summarize the conversation to free context.
    Compact,
    /// `review/start` on the thread itself: the working tree, or the given instructions.
    Review(Option<String>),
}

impl Command {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Review(_) => "review",
        }
    }

    pub(crate) fn request(&self, thread: &str) -> (&'static str, Value) {
        match self {
            Self::Compact => ("thread/compact/start", json!({"threadId": thread})),
            Self::Review(instructions) => {
                let target = match instructions {
                    Some(instructions) => json!({"type": "custom", "instructions": instructions}),
                    None => json!({"type": "uncommittedChanges"}),
                };
                (
                    "review/start",
                    json!({"threadId": thread, "target": target, "delivery": "inline"}),
                )
            }
        }
    }
}

pub(crate) fn list() -> Vec<SlashCommand> {
    vec![
        SlashCommand {
            native: Some(true),
            leaves_thread: None,
            name: "compact".into(),
            description: Some("Summarize the conversation to free up context".into()),
            input_hint: None,
        },
        SlashCommand {
            native: Some(true),
            leaves_thread: None,
            name: "review".into(),
            description: Some(
                "Review the uncommitted changes, or what the instructions describe".into(),
            ),
            input_hint: Some("[instructions]".into()),
        },
    ]
}

/// The command a message consists of: one text block starting with `/compact` or `/review`.
/// File-mention hint blocks are ignored, as Codex receives mentioned paths inside the text.
pub(crate) fn parse(content: &[ContentBlock]) -> Option<Command> {
    let mut message = None;
    for block in content {
        match block {
            ContentBlock::Text { text } if message.is_none() => message = Some(text.as_str()),
            ContentBlock::File { .. } => {}
            _ => return None,
        }
    }
    let text = message?.trim();
    let (name, rest) = text
        .strip_prefix('/')?
        .split_once(char::is_whitespace)
        .map_or((&text[1..], ""), |(name, rest)| (name, rest.trim()));
    match name {
        "compact" if rest.is_empty() => Some(Command::Compact),
        "review" => Some(Command::Review((!rest.is_empty()).then(|| rest.to_owned()))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text { text: text.into() }]
    }

    #[test]
    fn only_a_whole_command_message_runs_the_command() {
        assert!(matches!(parse(&text(" /compact ")), Some(Command::Compact)));
        assert!(matches!(
            parse(&text("/review")),
            Some(Command::Review(None))
        ));
        assert!(matches!(
            parse(&text("/review  the auth flow\nonly")),
            Some(Command::Review(Some(instructions))) if instructions == "the auth flow\nonly"
        ));
        for message in ["/compact now", "/compactly", "please /compact", "/reviews"] {
            assert!(parse(&text(message)).is_none(), "{message}");
        }
        let with_file = vec![
            ContentBlock::Text {
                text: "/review @src/auth.rs".into(),
            },
            ContentBlock::File {
                path: "src/auth.rs".into(),
                name: Some("auth.rs".into()),
            },
        ];
        assert!(matches!(
            parse(&with_file),
            Some(Command::Review(Some(instructions))) if instructions == "@src/auth.rs"
        ));
        let with_image = vec![
            ContentBlock::Text {
                text: "/compact".into(),
            },
            ContentBlock::Image {
                mime_type: "image/png".into(),
                data: Some(String::new()),
                uri: None,
            },
        ];
        assert!(parse(&with_image).is_none());
    }

    #[test]
    fn commands_become_codex_requests_on_the_same_thread() {
        let (method, params) = Command::Review(None).request("t");
        assert_eq!(method, "review/start");
        assert_eq!(
            params,
            json!({"threadId": "t", "target": {"type": "uncommittedChanges"}, "delivery": "inline"})
        );
        let (method, params) = Command::Compact.request("t");
        assert_eq!(
            (method, params),
            ("thread/compact/start", json!({"threadId": "t"}))
        );
    }
}
