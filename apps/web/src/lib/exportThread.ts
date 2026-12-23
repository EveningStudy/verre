import { client } from "~/api/client";
import type { Item, ThreadSummary } from "~/api/types";
import { answerMarkdown } from "~/components/chat/math";
import { saveBlob } from "./download";
import { copyText } from "./utils";
import { useStore } from "~/state/store";

/** Fetches all older pages of a thread so export/copy never silently truncates long threads.
 * A thread that is not open is read from its newest item without subscribing to it. */
export async function loadAllThreadItems(threadId: string): Promise<Item[]> {
  const open = useStore.getState().open[threadId];
  const items = open ? [...open.items] : [];
  const seen = new Set(items.map((item) => item.id));
  let before = open ? items[0]?.ordinal : Number.MAX_SAFE_INTEGER;
  let hasMore = open ? open.hasMore : true;
  while (hasMore) {
    if (before == null) throw new Error("Incomplete thread history");
    const page = await client().request("threads.items", { threadId, before, limit: 500, collapsed: true });
    const oldest = page.items[0]?.ordinal;
    if (oldest == null && !open && !page.hasMore) break;
    if (oldest == null || oldest >= before) throw new Error("Thread history changed during export");
    for (const item of page.items) {
      if (seen.has(item.id)) continue;
      seen.add(item.id);
      items.push(item);
    }
    before = oldest;
    hasMore = page.hasMore;
  }
  return items.sort((a, b) => a.ordinal - b.ordinal);
}

/** Export-specific preamble filter: drops narration before work only when a later assistant answer exists in that turn. */
function exportSkippedPreambles(items: Item[]): Set<string> {
  const skipped = new Set<string>();
  const spans: Item[][] = [];
  const seenTurnIds = new Set<string>();
  let current: Item[] = [];
  for (const item of items) {
    if (item.type === "user_message") {
      const opensTurn = !item.turnId || !seenTurnIds.has(item.turnId);
      if (item.turnId) seenTurnIds.add(item.turnId);
      if (opensTurn && current.length > 0) {
        spans.push(current);
        current = [item];
      } else {
        current.push(item);
      }
    } else {
      current.push(item);
      if (item.type === "turn_end") {
        spans.push(current);
        current = [];
      }
    }
  }
  if (current.length > 0) spans.push(current);

  for (const span of spans) {
    let lastMsgIdx = -1;
    let lastWorkIdx = -1;
    for (let i = 0; i < span.length; i += 1) {
      const it = span[i]!;
      if (it.type === "agent_message" && it.text.trim()) lastMsgIdx = i;
      else if (it.type === "reasoning" || it.type === "tool_call") lastWorkIdx = i;
    }
    for (let i = 0; i < span.length; i += 1) {
      const it = span[i]!;
      if (it.type === "agent_message" && i < lastWorkIdx && i < lastMsgIdx) {
        skipped.add(it.id);
      }
    }
  }
  return skipped;
}

export function formatThreadMarkdown(summary: ThreadSummary, items: Item[], agentName: string): string {
  const skipped = exportSkippedPreambles(items);
  const lines: string[] = [`# ${summary.title}`, ""];
  const meta = [agentName, summary.cwd].filter(Boolean).join(" · ");
  if (meta) {
    lines.push(`> ${meta}`, "");
  }

  const sections: { role: "user" | "assistant"; parts: string[] }[] = [];
  const push = (role: "user" | "assistant", text: string) => {
    const trimmed = text.trim();
    if (!trimmed) return;
    const last = sections.at(-1);
    if (last && last.role === role) last.parts.push(trimmed);
    else sections.push({ role, parts: [trimmed] });
  };

  for (const item of items) {
    if (item.type === "user_message") {
      const parts: string[] = [];
      for (const block of item.content) {
        if (block.type === "text" && block.text.trim()) parts.push(block.text.trim());
        else if (block.type === "image") parts.push("[image]");
        else if (block.type === "file") parts.push(`@${block.path}`);
      }
      push("user", parts.join("\n\n"));
    } else if (item.type === "agent_message" && !skipped.has(item.id) && item.text.trim()) {
      push("assistant", answerMarkdown(item.text));
    }
  }

  for (const section of sections) {
    lines.push(section.role === "user" ? "## User" : `## ${agentName}`, "", section.parts.join("\n\n"), "");
  }
  return `${lines.join("\n").trimEnd()}\n`;
}

export function safeMarkdownFilename(title: string) {
  const clean = title
    .trim()
    .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "-")
    .replace(/\s+/g, " ")
    .replace(/^[.\s-]+|[.\s-]+$/g, "")
    .slice(0, 80);
  const prefix = /^(con|prn|aux|nul|com[1-9]|lpt[1-9])(\.|$)/i.test(clean) ? "_" : "";
  return `${prefix}${clean || "conversation"}.md`;
}

/** Resolves to "empty" when the thread has no messages to copy. */
export async function copyThreadAsMarkdown(summary: ThreadSummary, agentName: string): Promise<boolean | "empty"> {
  const items = await loadAllThreadItems(summary.id);
  const conversation = items.some((item) => item.type === "user_message" || (item.type === "agent_message" && item.text.trim()));
  if (!conversation) return "empty";
  return copyText(formatThreadMarkdown(summary, items, agentName));
}

export async function exportThreadAsMarkdown(summary: ThreadSummary, agentName: string): Promise<void> {
  const items = await loadAllThreadItems(summary.id);
  const md = formatThreadMarkdown(summary, items, agentName);
  await saveBlob(safeMarkdownFilename(summary.title), new Blob([md], { type: "text/markdown;charset=utf-8" }));
}
