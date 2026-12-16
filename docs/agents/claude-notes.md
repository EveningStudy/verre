# Claude Code adapter notes

Verified on Windows with Claude Code 2.1.330. The adapter uses the installed executable and reads transcripts from `~/.claude/projects` or the `projects` directory under `CLAUDE_CONFIG_DIR`. References were the `@anthropic-ai/claude-agent-sdk` 0.3.330 npm package (`sdk.d.ts`, `core.mjs`) and the official Python SDK (`_internal/transport/subprocess_cli.py`, `_internal/query.py`). The adapter has no SDK dependency.

## Process and control channel

```text
claude -p --input-format stream-json --output-format stream-json --verbose
  --include-partial-messages --permission-prompts host --permission-prompt-tool=stdio
  --allow-dangerously-skip-permissions
  --include-hook-events --replay-user-messages --forward-subagent-text
  (--session-id <uuid> | --resume <uuid>)
```

`--permission-prompts host` accepted `initialize` by itself, but the native `Write` request was denied by the CLI without a host round-trip. Adding the SDK's `--permission-prompt-tool=stdio` produced `can_use_tool` with a native permission suggestion. `--allow-dangerously-skip-permissions` makes `bypassPermissions` selectable through `set_permission_mode` while retaining the CLI's normal startup permission mode. In the Windows control probe, `initialize` reported `default` with or without the flag, and only the launch with the flag accepted the switch to `bypassPermissions`. Model, mode and effort flags on start or resume carry explicit user choices. `--replay-user-messages` gives user UUID acknowledgments. `--forward-subagent-text` asks the CLI to include subagent text and thinking with its parent tool-use ID. There are no environment overrides. The CLI recorded these runs as `sdk-cli`, mapped to `Exec` with the raw label retained.

The handshake carries only `subtype: initialize`. Its reply supplies models, command metadata, the CLI version, permission mode, and account information. `Agent::info` exposes the subscription type or provider label. The `system/init` frame supplies the effective model and the native session ID, command names and tools. Raw frames are available in the session wire log. Both startup and `--resume` emitted the installed SessionStart hook's `ai-memory` output. Model and mode changes were acknowledged through `set_model` and `set_permission_mode`. Authentication is performed in the user’s Claude Code terminal.

On 2.1.330, a prompt-free `--no-session-persistence` probe reported `applied.effort: medium` through `get_settings`. `set_effort` returned an unsupported subtype error, and `set_model` with an `effort` field left the applied effort at `medium`. `apply_flag_settings` with `settings: { "effortLevel": "high" }` changed the session's applied effort to `high`. Verre uses this session-scoped control request while idle. If the CLI reports that the request is unsupported, Verre resumes the idle session with `--effort` and any saved model and permission mode choices. Verre keeps these choices in its thread overlay and passes them when resuming a detached session.

File rewind sends `rewind_files` with `user_message_id` and `dry_run`; checkpoints exist because Verre passes `CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=true`. The schema in the 2.1.337 executable answers `{canRewind, error?, filesChanged?, insertions?, deletions?, skippedLinks?}`, where `skippedLinks` is a count of files left alone for link safety. A preview carries the file list and line counts but never `skippedLinks`. A real rewind answers only `canRewind` and `skippedLinks` (0 when nothing was skipped). Verre requires only `canRewind`, because the files have already changed when the reply arrives.

## Trimmed native wire

IDs below are replaced with placeholders. Hook and initialization payloads are reduced to the fields shown. The markers in brackets summarize data present in the wire.

```text
> {"type":"control_request","request_id":"<init>","request":{"subtype":"initialize"}}
< {"type":"system","subtype":"hook_started","hook_event":"SessionStart"}
< {"type":"system","subtype":"hook_response","hook_event":"SessionStart",…}  [output contained ai-memory]
< {"type":"control_response","response":{"subtype":"success","request_id":"<init>","response":{…}}}  [14 models, 71 commands]
> {"type":"user",…,"message":{"role":"user","content":[{"type":"text","text":"Reply with exactly: OK"}]}}
< {"type":"system","subtype":"init","model":"claude-haiku-5-5",…}  [31 tools, 71 slash commands]
< {"type":"user","isReplay":true,…}
< {"type":"stream_event","user_message_uuid":"<prompt>","event":{"type":"message_start",…},…}
< {"type":"result","subtype":"success","stop_reason":"end_turn","duration_ms":1731,…}
  [next turn asks the Write tool to create a scratch file]
< {"type":"control_request","request_id":"<ask>","request":{"subtype":"can_use_tool","tool_name":"Write",…}}  [one suggestion]
> {"type":"user",…,"message":{"role":"user","content":[{"type":"text","text":"Reply with exactly: QUEUE"}]}}
> {"type":"control_response","response":{"subtype":"success","request_id":"<ask>","response":{"behavior":"deny",…}}}
< {"type":"user","isReplay":true,…}
< {"type":"stream_event","event":{"type":"message_start",…},…}
< {"type":"result","subtype":"success","stop_reason":"end_turn","duration_ms":2166,…}
```

The last two prompts produced one result. After the permission was answered, the CLI consumed the second prompt at the tool boundary and replied `QUEUE` during the original turn. The adapter reports `mid_turn_input` for this behavior. Delivery during uninterrupted text generation and the timing at other tool boundaries were not measured. The fake verifies that a replay acknowledgment for a folded prompt clears the extra pending entry when that turn ends.

Permission answers reference the original request ID. Allow-once returns the original `updatedInput`. Always-allow returns the CLI's own `permission_suggestions` as `updatedPermissions` when offered. `AskUserQuestion` returns `updatedInput.answers` keyed by question text. Plan approval is an interaction request. Denial, interrupt, and cancellations update the timeline. Always-allow, questions, plan approval, interrupt, compaction, rate limits, and subagent forwarding use synthetic coverage. The native test deliberately denies the request to avoid creating a file or storing a permission rule.

`result.usage` covers the main agent loop for that turn. The cumulative `result.modelUsage` includes subagents and auxiliary calls. The adapter uses it for the session total when available.

## Native settings in Verre

What a Claude Code user can choose, and where it is in Verre. Verre passes a choice only after
the user changes it.

| Setting | Claude Code switch | In Verre |
|---|---|---|
| Model | `--model`, `set_model`; list from `initialize.models` | Composer model picker |
| Effort | `--effort`, `apply_flag_settings` `effortLevel`; per model `supportedEffortLevels` | Composer thinking level |
| Permission mode | `--permission-mode`, `set_permission_mode` | Composer mode. The seven modes 2.1.346 documents are listed; a mode Claude reports beyond them is shown as reported |
| Fast mode | `apply_flag_settings` `fastMode`, right after `initialize` or when changed; per model `supportsFastMode` | Composer → more options → Speed. Print mode needs this opt-in (`fast_mode_disabled_reason: sdk_opt_in_required`). Hidden when Claude reports any other block, unless Fast is already chosen; then the Fast choice shows the reason |
| Fallback model | `--fallback-model` | Not offered; follows the Claude settings |
| Thinking off | per model `supportsThinkingOff` | Not offered |
| Account switch | `--allow-account-switch` | Not offered; account boundaries stay with Claude |

`node scripts/check-native-options.mjs claude` compares the installed `claude --help` flags and
the model fields of `initialize` with the decision recorded for each. Run it after Claude Code
updates; a new flag or model field fails the check until it is recorded there. The weekly
`.github/workflows/native-drift.yml` checks the latest Claude Code's flags the same way; it skips the
model fields with `--no-claude-models`, because reading them needs a signed-in Claude Code.

## Session management

Live sessions rename via Claude Code's `rename_session` control request (`source: "host"`), without detaching or interrupting a running turn. Detached sessions (and older CLIs without `rename_session`) fall back to Claude Code's local `/rename <name>` command in a one-off `claude -p --resume <id>` over stream-json (`duration_api_ms: 0`, `num_turns: 0`), which writes a `custom-title` record and a `/rename` command record that Verre's history hides. The opt-in automatic title runs an isolated `claude -p --output-format json --no-session-persistence --tools "" --disable-slash-commands --permission-mode dontAsk` request in an empty temporary folder with hooks disabled and a fast Haiku model when using Anthropic's standard endpoint, then saves the result through the native rename. Claude Code has no command that deletes one session (`claude rm` keeps the history and `claude purge` removes a whole project), so Verre offers no delete for Claude and never removes its files.

## History and contract gaps

Claude Code 2.1.330 supports `--resume <source-id> --fork-session --resume-session-at <assistant-uuid> --session-id <new-id>` and includes the selected transcript entry in the fork. Verre uses the last main-thread assistant entry's UUID at each turn boundary in live sessions and history.

Verre presents Claude's injected `<task-notification>` records as informational notices and updates matching in-progress tool calls for terminal task statuses. It suppresses signature-only thinking blocks in both the live and historical timelines.

The history listing scans top-level project JSONL files and skips large payload rows when it only needs metadata. It uses the CLI's title or summary records, then the first user prompt. The transcript reader reuses the live item mapping and associates subagent sidecars through their `toolUseId` or the parent tool result's `agentId`. Torn JSONL tails are skipped. The read-only native check listed 121 sessions in 4.14 seconds in the debug profile (119 `claude-desktop`, two `sdk-cli`). The largest file was 36,568,864 bytes and yielded 970 items in 0.46 seconds. The native `OK` assistant message had the same item ID in the live stream and after reading its transcript.

- `ToolCall` lacks typed child items. Claude Agent calls carry their nested timeline in `output.subagentItems` and preserve the native result in `output.result`.
- `SessionEvent` has no tool inventory event, so the inventory is visible in the raw `system/init` frame. `Session::native_id()` cannot represent an ID changed by a native session reset.
- Claude's message shape provides text and images. The adapter returns a bad-request error for a structured local file mention because it has no native representation that preserves the original prompt.
