import { client } from "~/api/client";
import type { Item, ThreadSummary } from "~/api/types";
import { stripRefTagsToMarkdown } from "~/components/chat/math";
import { copyText } from "./utils";
import { useStore } from "~/state/store";

/** Fetches all older pages of a thread so export/copy never silently truncates long threads. */
export async function loadAllThreadItems(threadId: string): Promise<Item[]> {
  const open = useStore.getState().open[threadId];
  let items = open?.items ? [...open.items] : [];
  let hasMore = open?.hasMore ?? false;

  while (hasMore) {
    const oldest = items[0]?.ordinal;
    if (oldest == null) break;
    const page = await client().request("threads.items", { threadId, before: oldest, limit: 200 });
    if (page.items.length === 0) break;
    const seen = new Set(items.map((item) => item.id));
    const older = page.items.filter((item) => !seen.has(item.id));
    if (older.length === 0) break;
    items = [...older, ...items].sort((a, b) => a.ordinal - b.ordinal);
    hasMore = page.hasMore;
  }
  return items;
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
      push("assistant", stripRefTagsToMarkdown(item.text));
    }
  }

  for (const section of sections) {
    lines.push(section.role === "user" ? "## User" : `## ${agentName}`, "", section.parts.join("\n\n"), "");
  }
  return `${lines.join("\n").trimEnd()}\n`;
}

export function downloadTextFile(filename: string, content: string, mime = "text/markdown;charset=utf-8") {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  document.body.appendChild(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function safeMarkdownFilename(title: string) {
  const clean = title
    .trim()
    .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "-")
    .replace(/\s+/g, " ")
    .replace(/^[.\s-]+|[.\s-]+$/g, "")
    .slice(0, 80);
  return `${clean || "conversation"}.md`;
}

export async function copyThreadAsMarkdown(summary: ThreadSummary, agentName: string): Promise<boolean> {
  const items = await loadAllThreadItems(summary.id);
  const md = formatThreadMarkdown(summary, items, agentName);
  return copyText(md);
}

export async function exportThreadAsMarkdown(summary: ThreadSummary, agentName: string): Promise<void> {
  const items = await loadAllThreadItems(summary.id);
  const md = formatThreadMarkdown(summary, items, agentName);
  downloadTextFile(safeMarkdownFilename(summary.title), md);
}
