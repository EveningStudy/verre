import type { Item } from "~/api/types";

export type MessageEditAction =
  | { kind: "rollback"; turnId: string }
  | { kind: "fork"; turnId: string }
  | { kind: "new_thread" };

/** Rejects synthetic `acp:`/`replay:` turn IDs (matching ACP backend fork validation). */
export function isNativeForkTurnId(turnId: string | null | undefined): turnId is string {
  if (!turnId) return false;
  const trimmed = turnId.trim();
  return trimmed.length > 0 && !trimmed.startsWith("acp:") && !trimmed.startsWith("replay:");
}

/** A message that joined a running turn cannot be taken back alone, so only the one that opened the
 * turn can be edited. The oldest loaded turn may open on a page that is not loaded yet. */
export function turnOpeners(items: readonly Item[], hasMore: boolean): Set<string> {
  const opened = new Set<string>();
  if (hasMore && items[0]?.turnId) opened.add(items[0].turnId);
  const openers = new Set<string>();
  for (const item of items) {
    if (item.type !== "user_message" || !item.turnId || opened.has(item.turnId)) continue;
    opened.add(item.turnId);
    openers.add(item.id);
  }
  return openers;
}

/** Maps each editable user message ID in `items` to the native edit action supported by the agent. */
export function resolveMessageEditActions({
  items,
  hasMore,
  canRollback,
  canForkAtTurn,
  lastUserMessageId,
}: {
  items: readonly Item[];
  hasMore: boolean;
  canRollback: boolean;
  canForkAtTurn: boolean;
  lastUserMessageId?: string;
}): Map<string, MessageEditAction> {
  const actions = new Map<string, MessageEditAction>();
  if (canRollback) {
    if (!lastUserMessageId) return actions;
    const openers = turnOpeners(items, hasMore);
    for (const item of items) {
      if (item.type === "user_message" && item.turnId && openers.has(item.id)) {
        actions.set(item.id, { kind: "rollback", turnId: item.turnId });
      }
    }
    return actions;
  }

  if (!canForkAtTurn) return actions;

  const openedTurns = new Set<string>();
  if (hasMore && items[0]?.turnId) openedTurns.add(items[0].turnId);
  let seenConversation = hasMore;
  let inTurn = hasMore;
  let prevTurnForkId: string | null = null;

  for (const item of items) {
    if (item.type === "turn_end") {
      seenConversation = true;
      inTurn = false;
      prevTurnForkId =
        item.stopReason !== "cancelled" && item.stopReason !== "error" && isNativeForkTurnId(item.turnId)
          ? item.turnId
          : null;
      continue;
    }

    if (item.type === "user_message") {
      const opensTurn = item.turnId ? !openedTurns.has(item.turnId) : !inTurn;
      if (item.turnId) openedTurns.add(item.turnId);
      if (opensTurn) {
        if (!seenConversation) {
          actions.set(item.id, { kind: "new_thread" });
        } else if (prevTurnForkId !== null) {
          actions.set(item.id, { kind: "fork", turnId: prevTurnForkId });
        }
      }
      seenConversation = true;
      inTurn = true;
      prevTurnForkId = null;
      continue;
    }

    if (item.type === "notice") continue;

    seenConversation = true;
    inTurn = true;
    prevTurnForkId = null;
  }

  return actions;
}
