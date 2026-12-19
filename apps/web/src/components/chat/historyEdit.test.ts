import { describe, expect, it } from "vitest";
import type { Item } from "~/api/types";
import { isNativeForkTurnId, resolveMessageEditActions, turnOpeners } from "./historyEdit";

let ordinal = 0;

function resetOrdinal() {
  ordinal = 0;
}

function user(id: string, turnId: string | null = null, text = "hi"): Item {
  return {
    type: "user_message",
    id,
    ordinal: ++ordinal,
    ts: 1,
    turnId,
    content: [{ type: "text", text }],
  };
}

function agent(id: string, turnId: string | null = null, text = "ok"): Item {
  return {
    type: "agent_message",
    id,
    ordinal: ++ordinal,
    ts: 2,
    turnId,
    text,
    streaming: false,
  };
}

function turnEnd(id: string, turnId: string | null, stopReason: "end_turn" | "cancelled" | "error" = "end_turn"): Item {
  return {
    type: "turn_end",
    id,
    ordinal: ++ordinal,
    ts: 3,
    turnId,
    stopReason,
    durationMs: 100,
    usage: null,
  };
}

function notice(id: string, level: "info" | "warning" | "error" = "info"): Item {
  return {
    type: "notice",
    id,
    ordinal: ++ordinal,
    ts: 1,
    turnId: null,
    level,
    text: "note",
    detail: null,
  };
}

describe("isNativeForkTurnId", () => {
  it("accepts non-empty native fork IDs and rejects synthetic or empty values", () => {
    expect(isNativeForkTurnId("step-4")).toBe(true);
    expect(isNativeForkTurnId("msg-uuid-1")).toBe(true);
    expect(isNativeForkTurnId(null)).toBe(false);
    expect(isNativeForkTurnId(undefined)).toBe(false);
    expect(isNativeForkTurnId("")).toBe(false);
    expect(isNativeForkTurnId("   ")).toBe(false);
    expect(isNativeForkTurnId("acp:turn-1")).toBe(false);
    expect(isNativeForkTurnId("replay:u1")).toBe(false);
  });
});

describe("turnOpeners", () => {
  it("keeps only the first user message in each turn and guards unloaded opening pages", () => {
    resetOrdinal();
    const items = [user("u1", "t1"), user("u1b", "t1"), agent("a1", "t1"), user("u2", "t2")];
    expect([...turnOpeners(items, false)]).toEqual(["u1", "u2"]);
    expect([...turnOpeners(items, true)]).toEqual(["u2"]);
  });
});

describe("resolveMessageEditActions", () => {
  it("uses rollback when supported even if per-turn fork is also available", () => {
    resetOrdinal();
    const items = [
      user("u1", "t1"),
      agent("a1", "t1"),
      turnEnd("e1", "t1"),
      user("u2", "t2"),
      user("u2b", "t2"),
      agent("a2", "t2"),
      turnEnd("e2", "t2"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: true,
      canForkAtTurn: true,
      lastUserMessageId: "u2b",
    });
    expect(actions.get("u1")).toEqual({ kind: "rollback", turnId: "t1" });
    expect(actions.get("u2")).toEqual({ kind: "rollback", turnId: "t2" });
    expect(actions.has("u2b")).toBe(false);
  });

  it("returns no rollback actions without a known last user message ID", () => {
    resetOrdinal();
    const items = [user("u1", "t1"), agent("a1", "t1"), turnEnd("e1", "t1")];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: true,
      canForkAtTurn: false,
    });
    expect(actions.size).toBe(0);
  });

  it("maps turn 1 to new_thread and later turns to fork at the previous turn_end", () => {
    resetOrdinal();
    const items = [
      notice("n0", "info"),
      user("u1", "turn-0"),
      agent("a1", "turn-0"),
      turnEnd("e1", "step-2"),
      user("u2", "turn-3"),
      agent("a2", "turn-3"),
      turnEnd("e2", "step-5"),
      user("u3", "turn-6"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.get("u1")).toEqual({ kind: "new_thread" });
    expect(actions.get("u2")).toEqual({ kind: "fork", turnId: "step-2" });
    expect(actions.get("u3")).toEqual({ kind: "fork", turnId: "step-5" });
  });

  it("skips mid-turn steer messages and turns after missing, null, or synthetic fork points", () => {
    resetOrdinal();
    const items = [
      user("u1", "t1"),
      agent("a1", "t1"),
      turnEnd("e1", "m1"),
      user("u2", "t2"),
      user("u2-steer", "t2"),
      agent("a2", "t2"),
      turnEnd("e2", null, "cancelled"),
      user("u3", "t3"),
      agent("a3", "t3"),
      turnEnd("e3", "m3", "error"),
      user("u3b", "t3b"),
      agent("a3b", "t3b"),
      turnEnd("e3b", "m3b", "cancelled"),
      user("u3c", "t3c"),
      agent("a3c", "t3c"),
      turnEnd("e3c", "replay:u3c"),
      user("u4", "t4"),
      agent("a4", "t4"),
      // no turnEnd before u5
      user("u5", "t5"),
      agent("a5", "t5"),
      turnEnd("e5", "m5"),
      user("u6", "t6"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.get("u1")).toEqual({ kind: "new_thread" });
    expect(actions.get("u2")).toEqual({ kind: "fork", turnId: "m1" });
    expect(actions.has("u2-steer")).toBe(false);
    expect(actions.has("u3")).toBe(false);
    expect(actions.has("u3b")).toBe(false);
    expect(actions.has("u3c")).toBe(false);
    expect(actions.has("u4")).toBe(false);
    expect(actions.has("u5")).toBe(false);
    expect(actions.get("u6")).toEqual({ kind: "fork", turnId: "m5" });
  });

  it("never treats the first visible message as turn 1 when older history is unloaded", () => {
    resetOrdinal();
    const items = [
      user("u5", "t5"),
      agent("a5", "t5"),
      turnEnd("e5", "step-10"),
      user("u6", "t6"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: true,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.has("u5")).toBe(false);
    expect(actions.get("u6")).toEqual({ kind: "fork", turnId: "step-10" });
  });

  it("allows forking from an initial turn_end when older history is unloaded", () => {
    resetOrdinal();
    const items = [
      turnEnd("e4", "step-8"),
      user("u5", "t5"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: true,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.get("u5")).toEqual({ kind: "fork", turnId: "step-8" });
  });

  it("clears a fork point if non-notice work appears after turn_end before the next user message", () => {
    resetOrdinal();
    const items = [
      user("u1", "t1"),
      agent("a1", "t1"),
      turnEnd("e1", "m1"),
      agent("a-stray", "t1"),
      user("u2", "t2"),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.get("u1")).toEqual({ kind: "new_thread" });
    expect(actions.has("u2")).toBe(false);
  });

  it("handles user messages with null turnId via turn boundaries", () => {
    resetOrdinal();
    const items = [
      user("u1", null),
      user("u1-followup", null),
      agent("a1", null),
      turnEnd("e1", "step-2"),
      user("u2", null),
    ];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: false,
      canForkAtTurn: true,
    });
    expect(actions.get("u1")).toEqual({ kind: "new_thread" });
    expect(actions.has("u1-followup")).toBe(false);
    expect(actions.get("u2")).toEqual({ kind: "fork", turnId: "step-2" });
  });

  it("returns empty map when agent supports neither rollback nor per-turn fork", () => {
    resetOrdinal();
    const items = [user("u1", "t1"), agent("a1", "t1"), turnEnd("e1", "t1"), user("u2", "t2")];
    const actions = resolveMessageEditActions({
      items,
      hasMore: false,
      canRollback: false,
      canForkAtTurn: false,
    });
    expect(actions.size).toBe(0);
  });
});
