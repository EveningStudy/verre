import type { ThreadSummary } from "~/api/types";
import type { NotificationKind } from "~/lib/notifications";

type Status = Pick<ThreadSummary, "status" | "unseenFailureId">;
type Attention = Status & Pick<ThreadSummary, "openQuestion" | "archived">;

const BUSY = new Set<ThreadSummary["status"]>(["running", "awaiting_input"]);

/** The agent is working, or is waiting for the user to answer it. */
export function isBusy(thread: Pick<ThreadSummary, "status">) {
  return BUSY.has(thread.status);
}

export function hasUnseenFailure(thread: Status) {
  return thread.status === "error" && !!thread.unseenFailureId;
}

/** Why the sidebar should draw the user's eye to a thread, if it should. A question the agent did
 * not wait on still needs its answer after the turn ends, unless the user put the thread away. */
export function threadAttention(thread: Attention): "input" | "error" | "running" | null {
  if (thread.status === "awaiting_input") return "input";
  if (hasUnseenFailure(thread)) return "error";
  if (thread.status === "running") return "running";
  return thread.openQuestion && !thread.archived ? "input" : null;
}

export function needsThreadAttention(thread: Attention) {
  return threadAttention(thread) !== null;
}

export function isExcludedCodexThread(thread: Pick<ThreadSummary, "agentId" | "origin" | "source">) {
  return thread.agentId === "codex" && (
    thread.source === "cloud" ||
    thread.origin === "chatgpt" ||
    thread.origin === "Codex desktop catalog (cloud)" ||
    thread.origin === "Codex desktop catalog (remote)"
  );
}

/** What a change of status asks of the user. Finishing arrives as its own event. */
export function transitionKind(
  before: ThreadSummary["status"],
  thread: Pick<ThreadSummary, "status" | "unseenFailureId" | "parent">,
): Exclude<NotificationKind, "complete"> | null {
  if (before === thread.status || thread.parent) return null;
  if (thread.status === "awaiting_input") return "input";
  return hasUnseenFailure(thread) ? "error" : null;
}

/** Whether a finished thread is one the user would want to hear about. */
export function completionCounts(thread: Pick<ThreadSummary, "agentId" | "origin" | "source" | "parent" | "archived">) {
  return !thread.parent && !thread.archived && !isExcludedCodexThread(thread);
}
