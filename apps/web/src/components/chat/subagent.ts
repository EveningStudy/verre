import type { Item, ItemOf } from "~/api/types";

type Call = ItemOf<"tool_call">;

/** What a history page says about a finished call whose body it left out. */
export function omittedBody(item: Item) {
  if (item.type !== "tool_call") return null;
  const block = item.content[0];
  return block?.type === "omitted" ? block : null;
}

function isShown(item: Item) {
  switch (item.type) {
    case "agent_message":
    case "reasoning":
      return item.text.trim() !== "";
    case "tool_call":
    case "notice":
      return true;
    default:
      return false;
  }
}

/**
 * The steps of a subagent that ran inside this call, for agents that nest them in the call's output
 * instead of giving the subagent a session of its own. Null when the call is not such a subagent;
 * empty when it has nothing to show yet or its steps were left out of the history page.
 */
export function subagentItems(call: Call): Item[] | null {
  const omitted = omittedBody(call);
  if (omitted) return omitted.subagent ? [] : null;
  const output = call.output;
  if (output === null || typeof output !== "object" || Array.isArray(output)) return null;
  const nested = output["subagentItems"];
  if (!Array.isArray(nested) || nested.length === 0) return null;
  // A step is live only while the call is: stopping the call leaves its open steps unfinished.
  const ordinal = call.status === "in_progress" ? call.ordinal : -1;
  return (nested as unknown as (Partial<Pick<Item, "id" | "ts" | "turnId">> & { kind?: object | null } | null)[])
    .filter((step) => typeof step?.id === "string" && typeof step.kind === "object" && step.kind !== null)
    .map((step) => ({ ...step!.kind, id: step!.id, ts: step!.ts ?? null, turnId: step!.turnId ?? null, ordinal }) as Item)
    .filter(isShown);
}

/** One line on what the subagent did last. */
export function subagentActivity(items: Item[]): string {
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index]!;
    if (item.type === "tool_call") return item.title;
    if (item.type === "agent_message" || item.type === "reasoning") {
      return item.text.trim().split("\n", 1)[0]!;
    }
  }
  return "";
}
