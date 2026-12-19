import type { Item, ItemOf } from "~/api/types";

type Call = ItemOf<"tool_call">;

/**
 * The steps of a subagent that ran inside this call, for agents that nest them in the call's output
 * instead of giving the subagent a session of its own. Null when the call carries none.
 */
export function subagentItems(call: Call): Item[] | null {
  const output = call.output;
  if (output === null || typeof output !== "object" || Array.isArray(output)) return null;
  const nested = output["subagentItems"];
  if (!Array.isArray(nested) || nested.length === 0) return null;
  // Steps share the call's ordinal: they were observed live exactly when the call was.
  return (nested as unknown as (Pick<Item, "id" | "ts" | "turnId"> & { kind: object })[]).map(
    ({ id, ts, turnId, kind }) => ({ ...kind, id, ts, turnId, ordinal: call.ordinal }) as Item,
  );
}

/** One line on what the subagent did last. */
export function subagentActivity(items: Item[]): string {
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index]!;
    if (item.type === "tool_call") return item.title;
    if ((item.type === "agent_message" || item.type === "reasoning") && item.text.trim()) {
      return item.text.trim().split("\n", 1)[0]!;
    }
  }
  return "";
}
