#!/usr/bin/env node
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const REGISTRY_RS = join(ROOT, "crates/verre-core/src/registry.rs");
const ACP_REGISTRY_URL = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

const UPSTREAM_MAP = {
  antigravity: {
    registryId: "antigravity-acp",
    // Verre invokes the user-installed `agy acp` CLI shim rather than the standalone `.par` archive.
    ignoreCmdDiff: true,
    ignoreArgsDiff: true,
  },
  devin: {
    registryId: "devin",
    // Verre appends `--process-model in-process` intentionally to uphold Rule #4 (no orphan daemons).
    expectedUpstreamArgs: ["acp"],
  },
  kiro: { registryId: "kiro" },
  gemini: { registryId: "gemini", expectedPackage: "@google/gemini-cli" },
  opencode: { registryId: "opencode" },
  cursor: { registryId: "cursor" },
  copilot: { registryId: "github-copilot-cli", expectedPackage: "@github/copilot" },
  goose: { registryId: "goose" },
  cline: { registryId: "cline", expectedPackage: "cline" },
  kimi: { registryId: "kimi-code", expectedPackage: "@moonshot-ai/kimi-code" },
  "qwen-code": {
    registryId: "qwen-code",
    expectedPackage: "@qwen-code/qwen-code",
    // Upstream registry passes `--experimental-skills`; Verre passes only `--acp` (Rule #1 zero injection).
    expectedUpstreamArgs: ["--acp", "--experimental-skills"],
  },
  droid: { registryId: "factory-droid", expectedPackage: "droid" },
  amp: { registryId: "amp-acp" },
  auggie: { registryId: "auggie", expectedPackage: "@augmentcode/auggie" },
  vibe: { registryId: "mistral-vibe" },
  kilo: { registryId: "kilo", expectedPackage: "@kilocode/cli" },
  grok: { registryId: "grok-build", expectedPackage: "@xai-official/grok" },
  deepseek: {
    // DeepSeek Harness (`dsh --profile acp`) is not listed in the CDN registry yet.
    registryId: null,
  },
  codebuddy: { registryId: "codebuddy-code", expectedPackage: "@tencent-ai/codebuddy-code" },
  pi: { registryId: "pi-acp", expectedPackage: "pi-acp" },
  trae: {
    // TRAE CLI (`traecli acp serve`) has no upstream ACP Registry entry.
    registryId: null,
  },
  rovo: {
    // The standalone Rovo CLI (`rovo acp`) has no upstream ACP Registry entry.
    registryId: null,
  },
};

function parseStringArray(raw) {
  return [...raw.matchAll(/"((?:[^"\\]|\\.)*)"/g)].map((m) => m[1]);
}

function parseEnvArray(raw) {
  const env = {};
  for (const m of raw.matchAll(/\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*\)/g)) {
    env[m[1]] = m[2];
  }
  return env;
}

function stableJson(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    return JSON.stringify(value);
  }
  const sorted = {};
  for (const key of Object.keys(value).sort()) {
    sorted[key] = value[key];
  }
  return JSON.stringify(sorted);
}

function parseVerreBuiltins(source) {
  const start = source.indexOf("const ACP_BUILTINS:");
  if (start < 0) throw new Error("Could not find ACP_BUILTINS in registry.rs");
  const end = source.indexOf("];", start);
  const block = source.slice(start, end);
  const entries = [];
  const re = /AcpBuiltin\s*\{([\s\S]*?)\}/g;
  let match;
  while ((match = re.exec(block)) !== null) {
    const body = match[1];
    const id = /id:\s*"([^"]+)"/.exec(body)?.[1];
    const name = /name:\s*"([^"]+)"/.exec(body)?.[1];
    const commands = parseStringArray(/commands:\s*&\[([^\]]*)\]/.exec(body)?.[1] ?? "");
    const defaultArgs = parseStringArray(/default_args:\s*&\[([^\]]*)\]/.exec(body)?.[1] ?? "");
    const defaultEnv = parseEnvArray(/default_env:\s*&\[([^\]]*)\]/.exec(body)?.[1] ?? "");
    if (id && name) entries.push({ id, name, commands, defaultArgs, defaultEnv });
  }
  return entries;
}

function basenameCmd(cmd) {
  return cmd
    .replace(/\\/g, "/")
    .split("/")
    .pop()
    .replace(/\.(exe|cmd|bat|par)$/i, "");
}

function stripPackageVersion(pkgSpec) {
  return pkgSpec.replace(/(?<=.)@[^@]+$/, "").split("==")[0];
}

function extractUpstreamSpecs(entry) {
  const dist = entry.distribution ?? {};
  const specs = [];
  if (dist.binary && typeof dist.binary === "object") {
    for (const [platform, target] of Object.entries(dist.binary)) {
      if (!target || typeof target !== "object") continue;
      specs.push({
        kind: "binary",
        platform,
        bin: basenameCmd(target.cmd ?? ""),
        args: target.args ?? [],
        env: target.env ?? {},
      });
    }
  }
  if (dist.npx) {
    const pkgName = stripPackageVersion(dist.npx.package ?? "");
    specs.push({
      kind: "npx",
      platform: "npx",
      pkg: pkgName,
      bin: pkgName.includes("/") ? pkgName.split("/").pop() : pkgName,
      args: dist.npx.args ?? [],
      env: dist.npx.env ?? {},
    });
  }
  if (dist.uvx) {
    const pkgName = stripPackageVersion(dist.uvx.package ?? "");
    specs.push({
      kind: "uvx",
      platform: "uvx",
      pkg: pkgName,
      bin: pkgName.includes("/") ? pkgName.split("/").pop() : pkgName,
      args: dist.uvx.args ?? [],
      env: dist.uvx.env ?? {},
    });
  }
  return specs;
}

async function fetchJson(url) {
  const res = await fetch(url, { signal: AbortSignal.timeout(20_000) });
  if (!res.ok) throw new Error(`GET ${url} failed with HTTP ${res.status}`);
  return res.json();
}

async function checkNpmPackage(pkg) {
  const res = await fetch(`https://registry.npmjs.org/${encodeURIComponent(pkg)}/latest`, {
    signal: AbortSignal.timeout(15_000),
  });
  if (res.status === 404) return { exists: false };
  if (!res.ok) throw new Error(`npm check for ${pkg} returned HTTP ${res.status}`);
  const data = await res.json();
  const bare = pkg.includes("/") ? pkg.split("/").pop() : pkg;
  return {
    exists: true,
    version: data.version,
    deprecated: data.deprecated ?? null,
    bins: typeof data.bin === "string" ? [bare] : Object.keys(data.bin ?? {}),
  };
}

const builtins = parseVerreBuiltins(readFileSync(REGISTRY_RS, "utf8"));
const upstream = await fetchJson(ACP_REGISTRY_URL);
const upstreamById = new Map((upstream.agents ?? []).map((a) => [a.id, a]));

const findings = [];

for (const preset of builtins) {
  const rule = UPSTREAM_MAP[preset.id];
  if (!rule) {
    findings.push({
      id: preset.id,
      severity: "warning",
      message: `Preset \`${preset.id}\` has no mapping in scripts/check-acp-registry.mjs.`,
    });
    continue;
  }
  if (rule.registryId === null) continue;

  const entry = upstreamById.get(rule.registryId);
  if (!entry) {
    findings.push({
      id: preset.id,
      severity: "high",
      message: `Upstream ACP Registry entry \`${rule.registryId}\` (mapped from Verre \`${preset.id}\`) disappeared from registry.json.`,
    });
    continue;
  }

  const specs = extractUpstreamSpecs(entry);
  if (specs.length === 0) {
    findings.push({
      id: preset.id,
      severity: "warning",
      message: `Could not extract distribution specs for \`${rule.registryId}\`.`,
    });
    continue;
  }

  const expectedArgs = rule.expectedUpstreamArgs ?? preset.defaultArgs;
  const seenPlatforms = new Set();
  for (const spec of specs) {
    if (!rule.ignoreArgsDiff) {
      // Antigravity Linux archive passes `--uid=`; ignore empty-value platform wrapper flags if primary matches.
      if (stableJson(spec.args) !== stableJson(expectedArgs)) {
        const key = `args:${spec.platform}`;
        if (!seenPlatforms.has(key)) {
          seenPlatforms.add(key);
          findings.push({
            id: preset.id,
            severity: "high",
            message: `Upstream args for \`${preset.id}\` (\`${rule.registryId}\` v${entry.version}, ${spec.platform}) changed: expected \`${JSON.stringify(expectedArgs)}\`, got \`${JSON.stringify(spec.args)}\`.`,
          });
        }
      }
    }

    if (stableJson(spec.env) !== stableJson(preset.defaultEnv)) {
      const key = `env:${spec.platform}`;
      if (!seenPlatforms.has(key)) {
        seenPlatforms.add(key);
        findings.push({
          id: preset.id,
          severity: "high",
          message: `Upstream env for \`${preset.id}\` (\`${rule.registryId}\` v${entry.version}, ${spec.platform}) changed: Verre has \`${stableJson(preset.defaultEnv)}\`, upstream has \`${stableJson(spec.env)}\`.`,
        });
      }
    }

    if (!rule.ignoreCmdDiff) {
      if (spec.kind === "binary" && spec.bin && !preset.commands.includes(spec.bin)) {
        findings.push({
          id: preset.id,
          severity: "high",
          message: `Upstream binary command for \`${preset.id}\` (\`${rule.registryId}\` v${entry.version}, ${spec.platform}) is \`${spec.bin}\`, not in Verre commands \`${JSON.stringify(preset.commands)}\`.`,
        });
      } else if ((spec.kind === "npx" || spec.kind === "uvx") && rule.expectedPackage && spec.pkg !== rule.expectedPackage) {
        findings.push({
          id: preset.id,
          severity: "high",
          message: `Upstream ${spec.kind} package for \`${preset.id}\` (\`${rule.registryId}\` v${entry.version}) changed from \`${rule.expectedPackage}\` to \`${spec.pkg}\`.`,
        });
      } else if ((spec.kind === "npx" || spec.kind === "uvx") && !rule.expectedPackage && spec.bin && !preset.commands.includes(spec.bin)) {
        findings.push({
          id: preset.id,
          severity: "high",
          message: `Upstream ${spec.kind} package bin for \`${preset.id}\` (\`${rule.registryId}\` v${entry.version}) is \`${spec.bin}\`, not in Verre commands \`${JSON.stringify(preset.commands)}\`.`,
        });
      }
    }
  }
}

for (const [label, pkg, expectedBin] of [
  ["claude", "@anthropic-ai/claude-code", "claude"],
  ["codex", "@openai/codex", "codex"],
]) {
  const info = await checkNpmPackage(pkg);
  if (!info.exists) {
    findings.push({ id: label, severity: "high", message: `npm package \`${pkg}\` was not found.` });
  } else {
    if (info.deprecated) {
      findings.push({
        id: label,
        severity: "high",
        message: `npm package \`${pkg}\` (v${info.version}) is marked deprecated: ${info.deprecated}`,
      });
    }
    if (info.bins.length === 0 || !info.bins.includes(expectedBin)) {
      findings.push({
        id: label,
        severity: "high",
        message: `npm package \`${pkg}\` (v${info.version}) bins are \`${JSON.stringify(info.bins)}\` (expected \`${expectedBin}\`).`,
      });
    }
  }
}

const markdownLines = [
  "## Upstream ACP & CLI Preset Drift Report",
  "",
  `Checked **${builtins.length}** built-in ACP presets against \`${ACP_REGISTRY_URL}\` plus \`@anthropic-ai/claude-code\` and \`@openai/codex\` on npm.`,
  "",
];
if (findings.length === 0) {
  markdownLines.push("All built-in presets match expected upstream commands, packages, arguments, and environment variables.");
} else {
  markdownLines.push(`Found **${findings.length}** upstream change(s) to review:`, "");
  for (const item of findings) {
    markdownLines.push(`- **[${item.severity.toUpperCase()}] \`${item.id}\`**: ${item.message}`);
  }
}
const markdown = `${markdownLines.join("\n")}\n`;

const args = process.argv.slice(2);
const jsonOutIdx = args.indexOf("--json");
if (jsonOutIdx >= 0 && args[jsonOutIdx + 1]) {
  writeFileSync(
    args[jsonOutIdx + 1],
    JSON.stringify({ hasDrift: findings.length > 0, count: findings.length, findings, markdown }, null, 2),
  );
}
console.log(markdown.trim());
if (args.includes("--strict") && findings.length > 0) {
  process.exit(2);
}
