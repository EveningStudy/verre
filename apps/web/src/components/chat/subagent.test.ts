import { describe, expect, it } from "vitest";
import type { ItemOf } from "~/api/types";
import { omittedBody, subagentActivity, subagentItems } from "./subagent";
import { diffLines, diffStats } from "./diffLines";

function call(output: unknown): ItemOf<"tool_call"> {
  return {
    type: "tool_call", id: "call", ordinal: 7, ts: 1, turnId: "turn", callId: "call", kind: "agent", name: "Agent",
    title: "Review", status: "in_progress", input: null, output, content: [], locations: [], childThreadIds: [],
  } as ItemOf<"tool_call">;
}

const SQL_COMMENTS =
  "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n--- old note\n+-- new note\n ctx\n@@ -9 +9 @@\n--- i;\n+++ i;\n";

describe("subagentItems", () => {
  it("reads nested steps at the call's ordinal", () => {
    const steps = subagentItems(call({
      result: null,
      subagentItems: [
        { id: "a", ts: 2, turnId: null, kind: { type: "agent_message", text: "Looking\nmore", streaming: false } },
        { id: "b", ts: 3, turnId: null, kind: { type: "turn_end", stopReason: "end_turn", usage: null, durationMs: null } },
      ],
    }))!;
    expect(steps).toHaveLength(1);
    expect(steps[0]).toMatchObject({ id: "a", ordinal: 7, type: "agent_message", text: "Looking\nmore" });
    expect(subagentActivity(steps)).toBe("Looking");
  });

  it("settles open steps once the call has ended and drops malformed ones", () => {
    const open = { id: "a", ts: 2, turnId: null, kind: { type: "tool_call", status: "in_progress", title: "Run" } };
    const stopped = { ...call({ subagentItems: [null, {}, { id: "x", kind: null }, open] }), status: "cancelled" as const };
    expect(subagentItems(stopped)).toMatchObject([{ id: "a", ordinal: -1 }]);
    expect(subagentItems(call({ subagentItems: [{ id: "p", kind: { type: "user_message", content: [] } }] }))).toEqual([]);
  });

  it("ignores calls without nested steps", () => {
    for (const output of [null, "text", [], {}, { subagentItems: [] }, { subagentItems: "x" }]) {
      expect(subagentItems(call(output))).toBeNull();
    }
    expect(subagentActivity([])).toBe("");
  });
});

describe("a call whose body stayed behind", () => {
  const collapsed = (subagent: boolean) =>
    ({
      ...call(null),
      status: "failed",
      content: [{ type: "omitted", files: [{ path: "a.ts", additions: 2, deletions: 1 }, { path: "b.ts", additions: 3, deletions: 0 }], exitCode: 101, subagent }],
    }) as ItemOf<"tool_call">;

  it("still tells the row its changes and subagent", () => {
    expect(diffStats(collapsed(false).content)).toEqual({ additions: 5, deletions: 1 });
    expect(subagentItems(collapsed(true))).toEqual([]);
    expect(subagentItems(collapsed(false))).toBeNull();
    expect(omittedBody(collapsed(false))).not.toBeNull();
    expect(omittedBody(call(null))).toBeNull();
  });

  it("shows changed lines that look like file headers", () => {
    const lines = diffLines({ type: "diff", path: "f", oldText: null, newText: null, unified: SQL_COMMENTS });
    expect(lines.filter((line) => line.kind === "add" || line.kind === "del")).toEqual([
      { kind: "del", text: "-- old note" },
      { kind: "add", text: "-- new note" },
      { kind: "del", text: "-- i;" },
      { kind: "add", text: "++ i;" },
    ]);
    expect(lines.filter((line) => line.kind === "hunk")).toHaveLength(2);
  });

  it("counts lines the way the core does", () => {
    const stats = (oldText: string | null, newText: string | null, unified: string | null = null) =>
      Object.values(diffStats([{ type: "diff", path: "f", oldText, newText, unified }]));
    expect(stats("a\nb\nc", "a\nx\nc\nd")).toEqual([2, 1]);
    expect(stats("a\nb\nc\nd", "b\nd\na\nc")).toEqual([2, 2]);
    expect(stats(null, "one\ntwo")).toEqual([2, 0]);
    expect(stats("old", "", "+x\ny")).toEqual([2, 0]);
    expect(stats(null, null, "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n+more")).toEqual([2, 1]);
    expect(stats(null, null, SQL_COMMENTS)).toEqual([2, 2]);
    const long = "line\n".repeat(2500);
    expect(stats(long, long)).toEqual([2501, 2501]);
    const oldLarge = Array.from({ length: 1500 }, (_, i) => `line ${i}`);
    const newLarge = oldLarge.flatMap((line, i) => (i % 7 === 0 ? [`${line} changed`, `extra ${i}`] : [line]));
    const block = { type: "diff" as const, path: "f", oldText: oldLarge.join("\n"), newText: newLarge.join("\n"), unified: null };
    const rendered = diffLines(block);
    const expected = {
      additions: rendered.filter((l) => l.kind === "add").length,
      deletions: rendered.filter((l) => l.kind === "del").length,
    };
    expect(diffStats([block])).toEqual(expected);
    expect(diffStats([block])).toEqual(expected);
  });
});
