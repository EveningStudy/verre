#!/usr/bin/env node
// Compares the settings that the installed Codex and Claude Code accept with the decisions recorded
// below, so a new native switch fails this check instead of silently missing from Verre.
// Run after the agent CLIs update and before a release: node scripts/check-native-options.mjs
// It starts each CLI only to read its own schema, help and model catalog; it sends no prompt.
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

// "option": a Verre composer option. "verre": Verre fills or reads it itself.
// "never: …": breaks a product rule. "unused: …": deliberately left to the agent's own defaults.
const CODEX_REQUEST_FIELDS = {
  additionalContext: "never: zero injection",
  allowProviderModelFallback: "unused: the provider's own fallback setting applies",
  approvalPolicy: "option",
  approvalsReviewer: "unused: approvals stay with the user",
  baseInstructions: "never: zero injection",
  clientUserMessageId: "unused",
  collaborationMode: "option",
  config: "never: would override ~/.codex/config.toml",
  cwd: "verre",
  cyberAccessProgram: "unused: Codex picks it automatically",
  daybreakEnabled: "unused: Daybreak program enrollment",
  daybreakProgramPropagationEnrolled: "unused: Daybreak program enrollment",
  developerInstructions: "never: zero injection",
  disabledPluginIds: "unused: plugins follow the Codex config",
  dynamicTools: "never: zero injection",
  effort: "option",
  environments: "unused: cloud environments",
  ephemeral: "unused: Verre keeps native history",
  excludeTurns: "verre",
  experimentalRawEvents: "unused: internal",
  history: "unused: unstable, Codex cloud only",
  historyMode: "unused",
  initialTurnsPage: "verre",
  input: "verre",
  mockExperimentalField: "unused: test only",
  model: "option",
  modelProvider: "unused: the provider comes from the Codex config",
  multiAgentMode: "unused: deprecated and ignored",
  outputSchema: "never: constrains the agent's answer",
  parentTurnId: "unused",
  path: "unused: unstable",
  permissions: "option",
  personality: "unused: deprecated",
  projectId: "unused: Codex project grouping",
  responsesapiClientMetadata: "unused",
  responsesapiClientMetadataPatch: "unused",
  rootTurnId: "unused",
  runtimeWorkspaceRoots: "unused: the project folder is the workspace",
  sandbox: "option",
  sandboxPolicy: "option",
  selectedCapabilityRoots: "unused: hosting platform",
  serviceName: "unused",
  serviceTier: "option",
  serviceTierForTurn: "unused: Verre sets the thread's tier",
  sessionStartSource: "unused",
  summary: "unused: reasoning summaries follow the Codex config",
  threadId: "verre",
  threadSource: "unused: analytics",
  toolOutput: "unused",
  turnTrigger: "unused: analytics",
  useSearchMcp: "unused: follows the Codex config",
};

// The fields Verre sends or reads in each request; losing one from that request is a break.
const CODEX_REQUIRED = {
  ThreadStartParams: ["approvalPolicy", "cwd", "model", "permissions", "sandbox", "serviceTier"],
  ThreadResumeParams: ["excludeTurns", "initialTurnsPage", "threadId"],
  TurnStartParams: ["collaborationMode", "effort", "input", "threadId"],
  ThreadSettingsUpdateParams: [
    "approvalPolicy",
    "collaborationMode",
    "effort",
    "model",
    "permissions",
    "sandboxPolicy",
    "serviceTier",
    "threadId",
  ],
};

const CODEX_MODEL_FIELDS = {
  additionalSpeedTiers: "verre",
  availabilityNux: "unused",
  availableAccessPrograms: "unused",
  defaultReasoningEffort: "verre",
  defaultServiceTier: "verre",
  description: "verre",
  displayName: "verre",
  hidden: "unused: model/list leaves hidden models out",
  id: "verre",
  inputModalities: "unused",
  isDefault: "verre",
  model: "verre",
  modelSpecialty: "unused",
  multiAgentVersion: "unused",
  serviceTiers: "verre",
  supportedReasoningEfforts: "verre",
  supportsPersonality: "unused: deprecated",
  upgrade: "unused",
  upgradeInfo: "unused",
};

const CLAUDE_FLAGS = {
  "--add-dir": "unused: the project folder is the workspace",
  "--agent": "unused: agents follow the Claude settings",
  "--agents": "never: zero injection",
  "--allow-account-switch": "unused: account boundaries stay with Claude",
  "--allow-dangerously-skip-permissions": "verre",
  "--allowedTools": "unused: permissions follow the Claude settings",
  "--append-system-prompt": "never: zero injection",
  "--autocompact": "unused: follows the Claude settings",
  "--ax-screen-reader": "unused: terminal UI",
  "--bare": "unused: would skip the user's hooks and CLAUDE.md",
  "--betas": "unused: API key users only",
  "--bg": "unused: Verre runs the session",
  "--brief": "unused: adds a tool",
  "--chrome": "unused: browser integration",
  "--cloud": "unused: cloud sessions",
  "--continue": "unused: Verre resumes by session ID",
  "--dangerously-skip-permissions": "unused: the permission mode option covers it",
  "--debug": "unused",
  "--debug-file": "unused",
  "--desktop": "unused",
  "--disable-slash-commands": "unused",
  "--disallowedTools": "unused: permissions follow the Claude settings",
  "--effort": "option",
  "--environment": "unused: cloud sessions",
  "--exclude-dynamic-system-prompt-sections": "never: changes the prompt",
  "--fallback-model": "unused: follows the Claude settings",
  "--file": "unused",
  "--fork-session": "verre",
  "--forward-subagent-text": "verre",
  "--from-pr": "unused",
  "--help": "unused",
  "--ide": "unused",
  "--include-hook-events": "verre",
  "--include-partial-messages": "verre",
  "--input-format": "verre",
  "--json-schema": "never: constrains the agent's answer",
  "--max-budget-usd": "unused: API key users only",
  "--mcp-config": "never: zero injection",
  "--model": "option",
  "--name": "unused: Verre keeps Claude's own title",
  "--no-chrome": "unused",
  "--no-session-persistence": "unused: Verre keeps native history",
  "--output-format": "verre",
  "--permission-mode": "option",
  "--permission-prompts": "verre",
  "--plugin-dir": "never: zero injection",
  "--plugin-url": "never: zero injection",
  "--print": "verre",
  "--prompt-suggestions": "unused",
  "--remote-control": "unused",
  "--remote-control-session-name-prefix": "unused",
  "--replay-user-messages": "verre",
  "--restricted": "unused: would drop the user's settings",
  "--resume": "verre",
  "--safe-mode": "unused: would drop the user's customizations",
  "--session-id": "verre",
  "--setting-sources": "unused: would drop settings sources",
  "--settings": "never: would add settings the user did not write; fast mode uses apply_flag_settings",
  "--strict-mcp-config": "unused",
  "--system-prompt": "never: zero injection",
  "--system-prompt-snapshot": "unused",
  "--teleport": "unused",
  "--tmux": "unused: terminal",
  "--tools": "unused: tools follow the Claude settings",
  "--verbose": "verre",
  "--version": "verre",
  "--worktree": "unused: Verre does not create worktrees",
};

const CLAUDE_MODEL_FIELDS = {
  description: "verre",
  displayName: "verre",
  overflow: "unused: every model is listed",
  resolvedModel: "verre",
  supportedEffortLevels: "verre",
  supportsAdaptiveThinking: "unused",
  supportsAutoMode: "unused: the permission mode option lists auto",
  supportsEffort: "unused: supportedEffortLevels decides",
  supportsFastMode: "verre",
  supportsThinkingOff: "unused",
  value: "verre",
};

function compare(label, native, known) {
  const missing = [...native].filter((name) => !(name in known)).sort();
  const stale = Object.keys(known).filter((name) => !native.has(name)).sort();
  for (const name of missing) console.log(`NEW   ${label} ${name}: decide how Verre handles it, then record it here`);
  for (const name of stale) console.log(`GONE  ${label} ${name}: no longer offered; remove it here and check the adapter`);
  if (!missing.length && !stale.length) console.log(`ok    ${label}: ${native.size} fields`);
  return missing.length + stale.length;
}

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { encoding: "utf8", shell: process.platform === "win32", windowsHide: true, ...options });
  if (result.error || result.status !== 0) {
    throw new Error(`${command} ${args.join(" ")} failed: ${result.error?.message ?? result.stderr}`);
  }
  return result.stdout;
}

function codex() {
  const dir = mkdtempSync(join(tmpdir(), "verre-codex-schema-"));
  try {
    run("codex", ["app-server", "generate-json-schema", "--experimental", "--out", dir]);
    const schema = JSON.parse(readFileSync(join(dir, "codex_app_server_protocol.v2.schemas.json"), "utf8"));
    const fields = (name) => Object.keys(schema.definitions?.[name]?.properties ?? {});
    const request = new Set(Object.keys(CODEX_REQUIRED).flatMap(fields));
    const version = run("codex", ["--version"]).trim();
    console.log(version);
    let problems = 0;
    for (const [name, required] of Object.entries(CODEX_REQUIRED)) {
      const present = new Set(fields(name));
      for (const field of required.filter((field) => !present.has(field))) {
        console.log(`GONE  Codex ${name}.${field}: Verre uses it there; update the adapter`);
        problems += 1;
      }
    }
    return problems + compare("Codex request", request, CODEX_REQUEST_FIELDS) + compare("Codex model", new Set(fields("Model")), CODEX_MODEL_FIELDS);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

/** The program itself rather than a shell, so stopping it cannot leave Claude Code running. */
function executable(name) {
  if (process.platform !== "win32") return name;
  const found = run("where", [name]).split(/\r?\n/).map((line) => line.trim());
  return found.find((path) => path.toLowerCase().endsWith(".exe")) ?? found[0];
}

async function claudeModels(cwd) {
  const program = executable("claude");
  if (process.platform === "win32" && !/\.exe$/i.test(program)) {
    throw new Error(`Run the check with the native claude.exe; ${program} is a wrapper that could outlive the check`);
  }
  const child = spawn(program, ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"], {
    cwd,
    windowsHide: true,
    stdio: ["pipe", "pipe", "ignore"],
  });
  const exited = once(child, "exit");
  const timers = [];
  const after = (ms, value) => new Promise((resolve) => timers.push(setTimeout(() => resolve(value), ms)));
  try {
    const reply = new Promise((resolve) => {
      createInterface({ input: child.stdout }).on("line", (line) => {
        try {
          const message = JSON.parse(line);
          if (message.type === "control_response" && message.response?.request_id === "verre-check") resolve(message.response.response);
        } catch {}
      });
    });
    child.stdin.write(`${JSON.stringify({ type: "control_request", request_id: "verre-check", request: { subtype: "initialize" } })}\n`);
    const initialize = await Promise.race([reply, after(60_000, null)]);
    if (!initialize) throw new Error("Claude Code did not answer initialize");
    return new Set((initialize.models ?? []).flatMap((model) => Object.keys(model)));
  } finally {
    child.stdin.end();
    const stopped = await Promise.race([exited.then(() => true), after(15_000, false)]);
    if (!stopped) {
      child.kill();
      await exited;
    }
    for (const timer of timers) clearTimeout(timer);
  }
}

async function claude() {
  const help = run("claude", ["--help"]);
  const flags = new Set([...help.matchAll(/^ {2}(?:-\w, )?(--[a-zA-Z0-9-]+)/gm)].map((match) => match[1]));
  console.log(`claude ${run("claude", ["--version"]).trim()}`);
  const cwd = mkdtempSync(join(tmpdir(), "verre-claude-check-"));
  try {
    return compare("Claude flag", flags, CLAUDE_FLAGS) + compare("Claude model", await claudeModels(cwd), CLAUDE_MODEL_FIELDS);
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
}

const only = process.argv[2];
let problems = 0;
if (!only || only === "codex") problems += codex();
if (!only || only === "claude") problems += await claude();
if (problems) {
  console.log(`\n${problems} native setting(s) need a decision. See docs/agents/codex-notes.md and claude-notes.md.`);
  process.exit(1);
}
