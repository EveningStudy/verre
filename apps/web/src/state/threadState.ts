import type { ThreadSummary } from "~/api/types";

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
