import type { AgentInfo, SessionManagement } from "~/api/types";

const NONE: SessionManagement = { rename: false, delete: false, archive: false, autoTitle: false };

/** What the agent's own interface lets Verre do to its stored sessions. */
export function managementOf(agents: readonly AgentInfo[], agentId: string): SessionManagement {
  return agents.find((agent) => agent.id === agentId)?.capabilities.sessionManagement ?? NONE;
}

/** The agent's own resume command for a session, ready to paste into a terminal. */
export function resumeCommand(management: SessionManagement, nativeId: string): string | null {
  const parts = management.resumeCommand;
  if (!parts?.length || !nativeId) return null;
  return parts.map((part) => quote(part === "{id}" ? nativeId : part)).join(" ");
}

function quote(part: string): string {
  return /^[\w@%+=:,./-]+$/.test(part) ? part : `"${part.replace(/(["\\$`])/g, "\\$1")}"`;
}
