import { describe, expect, it } from "vitest";
import type { ThreadStatus } from "~/api/types";
import { hasUnseenFailure, isBusy, needsThreadAttention, threadAttention } from "./threadState";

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
    const thread = { status, unseenFailureId, openQuestion: false, archived: false };
    expect(isBusy(thread)).toBe(busy);
    expect(hasUnseenFailure(thread)).toBe(failure);
    expect(needsThreadAttention(thread)).toBe(busy || failure);
  });

  it("forgets a failure once it has been seen", () => {
    expect(needsThreadAttention({ status: "error", unseenFailureId: null, openQuestion: false, archived: false })).toBe(false);
  });

  it("asks for an answer after the turn ended, without counting as busy", () => {
    const thread = { status: "idle" as const, unseenFailureId: null, openQuestion: true, archived: false };
    expect(threadAttention(thread)).toBe("input");
    expect(isBusy(thread)).toBe(false);
    expect(threadAttention({ ...thread, archived: true })).toBeNull();
    expect(threadAttention({ ...thread, status: "error", unseenFailureId: "failure-1" })).toBe("error");
    expect(threadAttention({ ...thread, status: "error" })).toBe("input");
    expect(threadAttention({ ...thread, status: "awaiting_input", archived: true })).toBe("input");
  });
});
