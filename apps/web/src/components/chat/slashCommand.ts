import type { SlashCommand } from "~/api/types";

const COMMAND = /^\/([A-Za-z][\w:.-]*)(?=\s|$)/;

/** The command a message starts with when it would take the agent to another conversation. The agent
 * matches it exactly and other spellings are text. */
export function threadLeavingCommand(draft: string, commands: readonly SlashCommand[]): string | null {
  const name = /^\/(\S+)/.exec(draft)?.[1];
  return commands.find((item) => item.leavesThread && item.name === name)?.name ?? null;
}

/** The name of the command a message starts with when the agent did not report that command,
 * so the user can see the text goes to the agent exactly as typed. */
export function unlistedCommand(draft: string, commands: readonly SlashCommand[], images = 0): string | null {
  const name = COMMAND.exec(draft.trimStart())?.[1];
  if (!name) return null;
  const command = commands.find((item) => item.name.toLowerCase() === name.toLowerCase());
  if (!command) return name;
  if (command.leavesThread) return threadLeavingCommand(draft, commands) ? null : name;
  if (command.native && (images > 0 || name !== command.name || (!command.inputHint && draft.trim() !== "/" + name))) return name;
  return null;
}
