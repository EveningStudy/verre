import { useEffect, useState } from "react";
import type { AgentSettings } from "~/api/types";

export function envText(env: Record<string, string>) {
  return Object.entries(env)
    .map(([key, value]) => `${key}=${value}`)
    .join("\n");
}

export function parseEnv(text: string) {
  const env: Record<string, string> = {};
  for (const line of text.split("\n")) {
    const index = line.indexOf("=");
    if (index > 0) env[line.slice(0, index).trim()] = line.slice(index + 1);
  }
  return env;
}

/** Follows the saved text, and keeps an edit until that text itself changes. */
function useSavedText(saved: string) {
  const state = useState(saved);
  const [, setText] = state;
  useEffect(() => setText(saved), [saved, setText]);
  return state;
}

/** The launch options being edited. Every save and reconnect replaces the whole settings object,
 * so edits are kept by comparing content, not identity. */
export function useAgentDraft(settings: AgentSettings) {
  const [binary, setBinary] = useSavedText(settings.binaryPath ?? "");
  const [args, setArgs] = useSavedText(settings.extraArgs.join("\n"));
  const [env, setEnv] = useSavedText(envText(settings.env));
  return { binary, setBinary, args, setArgs, env, setEnv };
}
