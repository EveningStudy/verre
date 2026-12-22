import type { ThreadSummary } from "~/api/types";
import type { NotificationKind } from "~/lib/notifications";

type Status = Pick<ThreadSummary, "status" | "unseenFailureId">;

const BUSY = new Set<ThreadSummary["status"]>(["running", "awaiting_input"]);

/** The agent is working, or is waiting for the user to answer it. */
export function isBusy(thread: Pick<ThreadSummary, "status">) {
  return BUSY.has(thread.status);
}

export function hasUnseenFailure(thread: Status) {
  return thread.status === "error" && !!thread.unseenFailureId;
}

/** Whether the sidebar should draw the user's eye to a thread. */
export function needsThreadAttention(thread: Status) {
  return isBusy(thread) || hasUnseenFailure(thread);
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
