//! Tool calls as a client shows them before the user opens one. A timeline page carries these, so
//! its size follows what is on screen instead of what the tools printed.

use std::collections::HashMap;

use verre_proto::*;

/// A body up to this size travels with its item: asking for it later would cost more.
pub(crate) const INLINE_TOOL_BYTES: usize = 1024;
/// Above this many cells the client shows a whole-file replacement instead of a line diff.
const MAX_DIFF_CELLS: usize = 4_000_000;

/// A call that can still change keeps its body, which the client shows while it runs.
pub(crate) fn collapses(tool: &ToolCall, body_bytes: usize) -> bool {
    body_bytes > INLINE_TOOL_BYTES
        && matches!(
            tool.status,
            ToolStatus::Completed | ToolStatus::Failed | ToolStatus::Cancelled
        )
}

pub(crate) fn collapse(tool: &mut ToolCall) {
    let files = tool
        .content
        .iter()
        .filter_map(|block| match block {
            ToolContent::Diff {
                path,
                old_text,
                new_text,
                unified,
            } => {
                let (additions, deletions) = line_counts(
                    old_text.as_deref(),
                    new_text.as_deref().unwrap_or_default(),
                    unified.as_deref(),
                );
                Some(ToolFileStats {
                    path: path.clone(),
                    additions,
                    deletions,
                })
            }
            _ => None,
        })
        .collect();
    let exit_code = tool.content.iter().find_map(|block| match block {
        ToolContent::Terminal { exit_code, .. } => *exit_code,
        _ => None,
    });
    let subagent = tool
        .output
        .as_ref()
        .and_then(|output| output.get("subagentItems"))
        .and_then(|items| items.as_array())
        .is_some_and(|items| !items.is_empty());
    tool.input = None;
    tool.output = None;
    tool.content = vec![ToolContent::Omitted {
        files,
        exit_code,
        subagent,
    }];
}

/// Counts what `diffLines.ts` shows, so a row reads the same before and after its
/// body arrives.
fn line_counts(old: Option<&str>, new: &str, unified: Option<&str>) -> (u32, u32) {
    if let Some(unified) = unified.filter(|text| !text.is_empty()) {
        if !unified.split('\n').any(|line| line.starts_with("@@")) {
            return (unified.split('\n').count() as u32, 0);
        }
        let mut counts = (0, 0);
        let mut in_hunk = false;
        for line in unified.split('\n') {
            if line.starts_with("@@") {
                in_hunk = true;
            } else if line.starts_with("diff --git") {
                in_hunk = false;
            }
            if !in_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
                continue;
            }
            match line.as_bytes().first() {
                Some(b'+') => counts.0 += 1,
                Some(b'-') => counts.1 += 1,
                _ => {}
            }
        }
        return counts;
    }
    let new: Vec<_> = new.split('\n').collect();
    let Some(old) = old else {
        return (new.len() as u32, 0);
    };
    let old: Vec<_> = old.split('\n').collect();
    let kept = if old.len() * new.len() > MAX_DIFF_CELLS {
        0
    } else {
        common_lines(&old, &new)
    };
    ((new.len() - kept) as u32, (old.len() - kept) as u32)
}

/// Length of the longest common subsequence.
fn common_lines(old: &[&str], new: &[&str]) -> usize {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old, new) = (&old[..old.len() - tail], &new[..new.len() - tail]);
    let mut ids = HashMap::new();
    let mut intern = |line| {
        let next = ids.len();
        *ids.entry(line).or_insert(next)
    };
    let old: Vec<_> = old.iter().map(|line| intern(*line)).collect();
    let new: Vec<_> = new.iter().map(|line| intern(*line)).collect();
    let mut row = vec![0usize; new.len() + 1];
    for line in &old {
        let mut diagonal = 0;
        for (index, other) in new.iter().enumerate() {
            let above = row[index + 1];
            row[index + 1] = if line == other {
                diagonal + 1
            } else {
                above.max(row[index])
            };
            diagonal = above;
        }
    }
    head + tail + row[new.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQL_COMMENTS: &str = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n\
        @@ -1,2 +1,2 @@\n--- old note\n+-- new note\n ctx\n\
        @@ -9 +9 @@\n--- i;\n+++ i;\n";

    #[test]
    fn counts_match_what_the_client_draws() {
        assert_eq!(line_counts(Some("a\nb\nc"), "a\nx\nc\nd", None), (2, 1));
        assert_eq!(
            line_counts(Some("a\nb\nc\nd"), "b\nd\na\nc", None),
            (2, 2),
            "a reordered file keeps its longest common run"
        );
        assert_eq!(line_counts(Some("same"), "same", None), (0, 0));
        assert_eq!(line_counts(None, "one\ntwo", None), (2, 0));
        assert_eq!(line_counts(Some("old"), "", Some("+x\ny")), (2, 0));
        assert_eq!(
            line_counts(
                None,
                "",
                Some("--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n+more")
            ),
            (2, 1)
        );
        assert_eq!(
            line_counts(None, "", Some(SQL_COMMENTS)),
            (2, 2),
            "a changed line that begins with -- or ++ is not a file header"
        );
        let long = "line\n".repeat(2500);
        assert_eq!(line_counts(Some(&long), &long, None), (2501, 2501));
    }

    #[test]
    fn a_collapsed_call_keeps_what_its_row_shows() {
        let mut tool = ToolCall {
            call_id: "c".into(),
            kind: ToolKind::Execute,
            name: Some("Bash".into()),
            title: "cargo test".into(),
            status: ToolStatus::Failed,
            input: Some(serde_json::json!({ "command": "cargo test" })),
            output: Some(serde_json::json!({ "subagentItems": [{ "id": "s" }] })),
            content: vec![
                ToolContent::Terminal {
                    command: None,
                    cwd: None,
                    output: "failed".into(),
                    exit_code: Some(101),
                },
                ToolContent::Diff {
                    path: "src/lib.rs".into(),
                    old_text: Some("a".into()),
                    new_text: Some("b".into()),
                    unified: None,
                },
            ],
            locations: Vec::new(),
            child_thread_ids: vec!["codex:child".into()],
        };
        assert!(!collapses(&tool, INLINE_TOOL_BYTES));
        assert!(collapses(&tool, INLINE_TOOL_BYTES + 1));
        collapse(&mut tool);
        assert_eq!((&tool.input, &tool.output), (&None, &None));
        assert_eq!(tool.child_thread_ids, ["codex:child"]);
        assert_eq!(
            tool.content,
            [ToolContent::Omitted {
                files: vec![ToolFileStats {
                    path: "src/lib.rs".into(),
                    additions: 1,
                    deletions: 1,
                }],
                exit_code: Some(101),
                subagent: true,
            }]
        );
        tool.status = ToolStatus::InProgress;
        assert!(!collapses(&tool, usize::MAX));
    }
}
