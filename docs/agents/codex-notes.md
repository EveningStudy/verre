# Codex app-server notes

## Installed protocol

Verified on Windows with `codex-cli 0.169.0`. The npm installation puts the
native executable in a platform package under `@openai/codex/node_modules`.
Verre launches that executable with `app-server` through the shared process
transport and Windows Job Object.

The local reference under `.orchestra/ref/codex-schema` was generated with
`app-server generate-json-schema --out` and `app-server generate-ts --out`.
The `experimental` subdirectory contains the same schema with `--experimental`
for collaboration presets, permission profile selection, and approval choices.

Trimmed handshake and history probe from the installed server:

```text
> {"id":1,"method":"initialize","params":{"clientInfo":{"name":"verre","title":"Verre","version":"0.1.0"},"capabilities":{"experimentalApi":true}}}
< {"id":1,"result":{"userAgent":"verre/0.169.0 (…)","platformOs":"windows",…}}
> {"method":"initialized"}
> {"id":2,"method":"thread/list","params":{"limit":3,"modelProviders":[],"sourceKinds":["cli","vscode","exec","appServer","subAgent","subAgentReview","subAgentCompact","subAgentThreadSpawn","subAgentOther","unknown"],"useStateDbOnly":true}}
< {"id":2,"result":{"data":[{"originator":"codex_exec","source":"exec",…},…],"nextCursor":"<cursor>"}}
```

- Stdio uses one JSON message per line and bare envelopes. A numeric or string
  server request ID can be returned verbatim in the response envelope.
- `initialize.clientInfo.name` became `originator: "verre"` on live scratch
  threads, which the server classified with `source: "vscode"`. Older
  sub-agent records can contain `source.subagent.thread_spawn.parent_thread_id`.
- `thread/list` defaults to interactive sources. Verre sets all known source
  kinds and `modelProviders: []` on every cursor page. `useStateDbOnly` keeps the
  listing from scanning rollouts to repair metadata. Archived history is outside
  this listing because `SessionRecord` has no archived state.
- `thread/start` accepts named `permissions` profiles. It has no reasoning or
  collaboration fields in this version. User-selected effort and collaboration
  mode go on the first `turn/start`. Later edits use `thread/settings/update`.
- `model/list` returned the current provider's catalog. Its reasoning efforts
  are per model. It reports neither prices nor a cheapest-model flag, so the
  live test uses catalog affordability descriptions and the lowest offered effort.
- `permissionProfile/list` returned `:read-only`, `:workspace`, and
  `:danger-full-access`, all allowed on this installation. `collaborationMode/list`
  returned Plan and Default. `configRequirements/read` returned null allowlists
  for approval policies and login methods.
- `skills/list` (0.173) returns each skill's `name`, `path` to its `SKILL.md`,
  `enabled`, `scope` and descriptions; plugin skills are named
  `plugin:skill`. The composer's `@` menu offers the enabled ones and
  insert `$name`, which Codex resolves from the text (`codex-rs/skills`
  `extract_tool_mentions`). Names shared by several skills are inserted as
  `[$name](path)` so Codex picks the exact file. No structured input is sent.
- `UserInput::Mention` selects skills, plugins, apps and MCP servers by path
  (`plugin://`, `app://`, `mcp://`, `skill://`, or a path ending in
  `SKILL.md`). It is not a file mention, so Verre drops `file` hints for Codex
  and the mentioned path stays in the text, as in the Codex TUI.
- The app-server reports no slash commands. `/compact` and `/review` of the
  Codex TUI exist as `thread/compact/start` and `review/start`, so the adapter
  lists those two and runs the method when a message is exactly one of them,
  also as the first message of a new thread. `/review` reviews the uncommitted
  changes, and `/review <text>` uses the text as custom instructions, delivered
  inline. A review reports its reviewer's turn on the parent thread with
  `turn/started`, so the turn Verre tracks is the one `review/start` returned.
  Any other `/word` goes out as typed and the composer says so.
- `thread/name/set`, `thread/archive`, `thread/unarchive` and `thread/delete`
  work on stored threads without resuming them. `thread/resume` refuses an
  archived thread, so continuing one unarchives it first. Unarchiving a thread
  that is still loaded fails with an active-writer error, which is not
  transient. `thread/delete` keeps the review sub-threads a thread spawned, so
  Verre deletes those exact sub-sessions with it. The opt-in automatic title
  runs an isolated `codex exec --ephemeral --skip-git-repo-check -s read-only`
  request in an empty temporary folder with hooks, plugins, apps, connectors,
  and configured MCP servers disabled, using only the opening prompt and a fast
  catalog model (falling back to the default model) with the lowest supported
  reasoning effort, then saves the result via `thread/name/set`.
- A catalog list that fails for another reason than an older Codex lacking the
  method makes `agents.options` fail instead of returning, and caching, a
  partial set of choices.
- `thread/sample` answers side questions (`/btw`) against the thread's latest
  turn without injecting instructions or modifying thread history; Verre sends
  `allowInProgressTurn: true` only while a turn is active so idle side questions
  remain compatible with older Codex builds. When the latest turn ID was not
  hydrated on resume (such as right after `thread/fork`), Verre reads the newest
  turn via `thread/turns/list` (`sortDirection: "desc"`, `limit: 1`).
- `accountSession/add` (multi-account ChatGPT sign-in) is left to Codex's own
  account flow; `thread/images/read` (on-demand history image readback) is
  recorded in `scripts/native-surface.json` and unused while transcripts stay
  self-contained.
- `account/read` reported a ChatGPT account alongside the custom model catalog.
  `account/rateLimits/read` returned a snapshot. Rolling notifications can omit
  previously observed fields, so the adapter merges snapshots by limit ID.

## Rollout files

Codex starts a paginated thread by default. Its rollout files are never rewritten: `thread/revert`
keeps the thread ID and moves the thread to a new file, `rollout-<time>-<thread ID>_<file ID>`, and
`threads.rollout_path` in the state database names the current one. `history_base` in that file's
`session_meta` says which earlier file it continues and the uncompressed byte its part of it ends
at (`thread_id` there is a file ID); without one the thread was reverted to its start. A fork uses the
same field to refer to its parent's file. The disk reader follows these references, so turns undone in
Codex stay out and turns a fork inherits are shown. What a subagent (`attached_thread`) inherits is
left out, as Codex does. A file that is gone leaves a notice in the thread. Files without
`history_mode: "paginated"` are joined in the order of their names.

## Context usage

`thread/tokenUsage/updated` reports the last request and the thread's running total. The context
in use is `last.totalTokens`, the figure the rollout's `token_count` gives for stored threads;
the running total is never used for it.

## Validation

The fake app-server verifies bare envelopes, the exact prompt payload, explicit
option forwarding, command approval, live terminal output, steering, interruption,
usage, history paging and reading, resume, and recovery after process exit.
An excerpt from its approval exchange with the adapter:

```text
< {"id":"server-command","method":"item/commandExecution/requestApproval","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"command","availableDecisions":["accept","decline"]}}
> {"id":"server-command","result":{"decision":"accept"}}
< {"method":"item/commandExecution/outputDelta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"command","delta":"approved\n"}}
```

The November 23, 2026 live run read 45 items from an existing `exec` thread and
listed two 50-thread pages. The scratch thread answered `OK`, resumed by ID,
and returned the same answer on readback. The second live turn received a
permission interaction whose displayed detail did not contain the expected
scratch marker. The test stopped before replying, and a read-only probe later
reported that turn as interrupted. The original approval envelope was unavailable
after exit. The test now also checks the associated command item and prints a
trimmed approval envelope on failure. Those diagnostics are pending a future
live run.

## Native settings in Verre

What a Codex user can choose, and where it is in Verre. Verre passes a choice to Codex only
after the user changes it.

The new-thread preview reads `model` and `model_reasoning_effort` from the working
directory's `config/read` response. An explicit choice takes precedence. If the
configured model is unavailable or the chosen model lacks the configured effort,
the preview falls back to the corresponding default from `model/list`. Previewing
these defaults does not add overrides to `thread/start` or `turn/start`.

| Setting | Codex field | In Verre |
|---|---|---|
| Model | `model` | Composer model picker |
| Reasoning effort | `effort`, per model `supportedReasoningEfforts` | Composer thinking level |
| Speed | `serviceTier`, per model `serviceTiers` | Composer → more options → Speed. Standard sends `default`; the other choices and their names come from the model. Hidden for models without tiers and when the Codex `fast_mode` feature is off |
| Collaboration mode | `collaborationMode`, `collaborationMode/list` | Composer mode |
| Sandbox profile | `permissions`, `permissionProfile/list` | Composer mode |
| Approval policy | `approvalPolicy` | Composer approval slot |
| Sandbox (Codex without profiles) | `sandbox`, `sandboxPolicy` | Composer mode |
| Reasoning summary | `summary` | Not offered; follows `model_reasoning_summary` in the Codex config |
| Approval reviewer | `approvalsReviewer` | Not offered; approvals stay with the user |

`node scripts/check-native-options.mjs codex` compares the installed app-server schema (with
`--experimental`) with the decision recorded for every field of `thread/start`, `thread/resume`,
`turn/start`, `thread/settings/update` and `Model`, and checks that each request still has the fields
Verre sends in it. It also compares every app-server request, notification and server request with
`scripts/native-surface.json`, so a new native capability shows up even where Verre has no decision
table yet; record it with `--update-surface` once decided. Run it after Codex updates; a new or
missing field or method fails the check until it is recorded. The weekly
`.github/workflows/native-drift.yml` runs it against the latest Codex and opens or updates an issue
when something changed.

## Contract gaps

- `Agent::authenticate` returns only success or error. The browser-based
  ChatGPT flow fits this interface. Device-code login needs a way to show its
  verification URL and one-time code. API key and externally managed token modes
  require credentials supplied by the client, so those stay in Codex's own
  sign-in flow.
- `Question` has no secret-field marker and no structured JSON
  schema field. The adapter supports ordinary user-input questions and primitive
  MCP form fields, and rejects requests for secret input. URL elicitations surface
  the URL in the request detail. `RequestBody` has no dedicated browser action.
- The shared transport logs complete wire envelopes in memory and has no
  per-method redaction. The adapter starts the native browser flow and does not
  submit credentials. The wire excerpts here omit account details, local paths,
  provider model IDs, and history contents.
