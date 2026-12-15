# Verre: instructions for coding agents

Verre is a lightweight, clean, unified entry point for native coding agents already installed on the user's machine (Claude Code, Codex, built-in ACP presets such as Antigravity, Devin, and Kiro, plus custom ACP commands). It starts the official, unmodified agent binaries, shows their sessions in one interface modelled on T3 Code, and stays out of the way. It is a thin client. It is never an agent harness.

Read `docs/ARCHITECTURE.md` before changing the core, `docs/API.md` before touching the UI protocol, and `docs/DESIGN.md` before adding features or changing the UI.

## Product rules (never break these)

1. **Zero injection.** What the user typed is what the agent receives. Never add system prompts, developer instructions, skills, MCP servers, tools, wrapper text, or replayed history. Model, mode, and thinking-level choices are passed only through the agent's own switches, and only when the user changed them. (Client-side input helpers like voice transcription or draft restore fill the composer visibly before sending.) The one request Verre writes itself is the automatic title the user can turn on in Settings → Threads (off by default): a side request through the agent's own interface that never enters the conversation, stated in the setting together with its cost.
2. **Native data sovereignty.** Each agent owns its own data. Verre writes its own state only under `~/.verre` (`VERRE_HOME` overrides it) and in the folders the user picks in Settings → Storage for quick chats and voice models. Verre itself never creates, modifies, or deletes anything under `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`, Devin's config directories, or other tools' stores; it opens their SQLite files read-only and never checkpoints their WAL. A session-management action the user explicitly starts (such as rename or delete) goes through the agent's own official interface, exactly as if the user did it in that agent, and states its scope before it runs; when an agent offers no such interface, Verre says so instead of imitating it on the agent's files. Verre never creates a native session it cannot remove only to read options. Never silently write hidden files or config into a project workspace — only explicit, user-triggered standard workspace actions (such as creating a folder) may touch the workspace, leaving no Verre residue. (The agents themselves keep writing their own sessions and logs; that is native behaviour.)
3. **Native runtimes only.** Launch the official agent binaries found on the machine. Never download an agent binary. Never read, copy, forward, or store credentials. Sign-in always happens inside the agent's own flow. (Optional client-side extras such as offline voice models live under `~/.verre` or the folder the user picks for them, stay zero-download by default, and are installed or removed only when requested by the user.)
4. **No orphans.** Every managed child process dies when Verre exits (Windows Job Object; Unix process group and descendant watchdog). While running, warn and ask for confirmation before releasing a session or quitting if active background work is detected rather than silently killing it.
5. **Light — in runtime and scope.** One Rust process, system WebView; no Node, Electron, or bundled browser at runtime. Idle agent processes are released and resumed on demand. Stay light in product scope too: Verre is a thin client for conversation, approvals, history, read-only diff inspection, and private remote access — never a built-in IDE, code editor, terminal emulator, or multi-agent workflow orchestrator. Hand editing and terminal work off to external tools.
6. **Capability-driven, not privileged.** The UI skeleton, slot order, and interaction rules treat every agent equally — no agent gets artificial restrictions or proprietary favoritism. When an agent's native protocol exposes a useful capability (rate limits, mid-turn steering, fork, multi-dimensional permissions), surface it through unified capability slots rather than hiding native value or building bespoke one-off UIs.
7. **Progressive disclosure.** The primary interface surfaces only user intent, items needing human action, and final answers. Intermediate reasoning, tool logs, code diffs, linked child sessions, internal or automated sessions, and raw protocol traffic stay collapsed or inside on-demand drawers by default — nothing is hidden from inspection, and nothing competes with the conversation.
8. **Bounded, visible data.** Everything Verre stores has a reason, an upper bound or a cleanup trigger, and shows up in Settings → Storage. Diagnostics never grow without limit, Verre's own records of a native session go away when that session does, and neither cleanup nor uninstalling ever removes the user's work files.
9. **No silent failure.** When a native capability cannot be read, the history index cannot open, a draft cannot be kept, or input will not do what it looks like (an unrecognised `/command` that would go out as text), the user sees it. A failed read is never presented as the agent not supporting something.

## Design & anti-bloat discipline

Every feature or UI change must protect the whole product from incremental bloat and drift. See `docs/DESIGN.md` for details.

- **Decision hierarchy:** (1) the product rules above, then (2) T3 Code as the concrete UI/UX reference (read-only checkout at `.orchestra/ref/t3code` when available), then (3) the specific feature request.
- **Check T3 Code before designing UI:** For layout, button placement, controls, interaction hierarchy, and settings grouping, inspect `.orchestra/ref/t3code` first and follow its structure by default. Never copy anything from T3 Code that breaks Verre's product rules (prompt/MCP injection, heavy Electron/Node runtime, agent-specific privilege, bloated harness-only tabs) and never copy its name, trademark, or logos.
- **No dumping into existing buckets:** Never lazily append controls into the composer bar or the "General" settings section. Prefer sensible defaults over new toggles; split a dedicated settings section once a sub-domain has more than ~2 related settings or a section feels crowded.
- **Guard the whole, not just the diff:** Before implementing, check whether the change makes the surrounding surface awkward or inconsistent across agents, and tidy the affected structure instead of stacking patches. If a user request risks bloating or drifting Verre away from its philosophy, speak up plainly and propose a cleaner alternative before coding.
- **Single state authority, no whack-a-mole flags:** Keep shared state rules (such as live/idle/offline, archived, unread, or notification eligibility) in one canonical helper rather than scattering ad-hoc boolean checks across components, and put per-agent differences into capability or preset metadata rather than branching on specific agent IDs in shared UI or core logic. Cover the full state matrix in tests when changing state transitions.
- **Prefer subtraction and reuse over new layers:** Review and fix passes should remove or consolidate duplicate state, locks, menus, and notices rather than stacking new protocol events, flags, or banners. Never add a new event, lock, setting, or inline composer notice when an existing mechanism covers the boundary.
- **Test defaults and neighbors on UI changes:** Beyond testing the new input or state, verify default values (including decimals like `15.5px`), empty states, narrow widths, and adjacent controls in real rendered views so one fix does not clip or break another.

## Layout

- `crates/verre-proto`: wire contract (Rust types, TypeScript bindings generated by `cargo test -p verre-proto`). Owned by the orchestrator: workers must not edit it silently, and must propose a contract change rather than hardcoding UI workarounds when a clean fix requires protocol support.
- `crates/verre-core`: agent adapters, session manager, history readers, linking, index, HTTP/WebSocket server.
- `crates/verre-cli`: the `verre` binary (`verre serve`, `verre probe`, ...).
- `apps/web`: React UI (Vite, Tailwind 4, Base UI). Built output is embedded in the core.
- `apps/desktop`: Tauri 2 shell.
- `docs/`: architecture, API, protocol notes per agent.

## Commands

- Rust: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- Web: `pnpm --dir apps/web install`, `pnpm --dir apps/web typecheck`, `pnpm --dir apps/web build`, `pnpm --dir apps/web dev`.
- Native settings: `node scripts/check-native-options.mjs` after Codex or Claude Code updates and before a release. It reads their schema, help and model list without sending a prompt, and fails on any setting or Codex method Verre has not decided on (`--update-surface` records the Codex methods once decided). `.github/workflows/native-drift.yml` runs it weekly against the latest releases.
- On this Windows machine cargo lives in `~/.cargo/bin`; add it to `PATH` if the shell does not have it.

## Conventions

- English in code, comments, docs and commit messages. Non-English only in localized READMEs (`docs/readme/`) and UI translations (`apps/web/src/i18n/`).
- Promptly clean up unused build artifacts when doing so will not disrupt development. Keep active builds and binaries in use.
- No comments unless the code cannot show why.
- Handle errors at real boundaries; do not wrap every line.
- New dependencies: add with `cargo add` / `pnpm add`, prefer versions published more than 7 days ago, keep the tree small. The core must stay light.
- Commits: small, imperative subject line, no AI attribution. Push to `origin/main` only in the primary session when authorized by the owner; never create tags, publish GitHub Releases, or add remotes unless explicitly asked. Delegated workers never commit or push.
- Tests that need a live agent are `#[ignore]` and are run on purpose, never in the default test run. Default tests use the fake agents in `crates/verre-core/tests/fixtures`.

## Live agents on the development machine

- Binaries are found the way the app finds them (`verre agents` shows the paths). Override with `VERRE_ACP_DEVIN` and the settings file when a test needs a specific binary.
- Live tests spend the owner's quota. Keep prompts tiny (for example: reply with one word), use the cheapest model, and do not loop.
- Subscriptions have small quotas: at most a handful of short live prompts per task.
- `devin acp` must be started with `--process-model in-process` in tests so no daemon is left behind. It needs the ACP `authenticate` call (`devin-browser`) in every new process; that opens a browser tab and completes by itself.
- Never run agents with permission-bypass flags against anything but a scratch directory under `.orchestra/`.

## When you are called non-interactively by the orchestrator

- Do not read, update, commit or push `~/ai-memory`; the orchestrator keeps the records.
- Do not call other agent CLIs as helpers. Starting them to test Verre's adapters is the job; delegating your work to them is not.
- Stay inside the task. If a clean root-cause fix needs a `verre-proto` or cross-layer change outside your scope, stop and propose it rather than shipping a local special-case workaround.
- Finish with a short report: what changed, what you ran and its result, what you could not verify, open questions.
