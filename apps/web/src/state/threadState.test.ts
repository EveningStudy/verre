import { describe, expect, it } from "vitest";
import type { ThreadStatus } from "~/api/types";
import { hasUnseenFailure, isBusy, needsThreadAttention } from "./threadState";

const STATUSES: ThreadStatus[] = ["idle", "running", "awaiting_input", "error"];

describe("thread state", () => {
  it.each(
    STATUSES.flatMap((status) =>
      [null, "failure-1"].map((unseenFailureId) => ({
        status,
        unseenFailureId,
        busy: status === "running" || status === "awaiting_input",
        failure: status === "error" && unseenFailureId !== null,
      })),
    ),
  )("$status with unseen failure $unseenFailureId", ({ status, unseenFailureId, busy, failure }) => {
    const thread = { status, unseenFailureId };
    expect(isBusy(thread)).toBe(busy);
    expect(hasUnseenFailure(thread)).toBe(failure);
    expect(needsThreadAttention(thread)).toBe(busy || failure);
  });

  it("forgets a failure once it has been seen", () => {
    expect(needsThreadAttention({ status: "error", unseenFailureId: null })).toBe(false);
  });
});
