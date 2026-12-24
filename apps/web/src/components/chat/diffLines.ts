import type { ToolContent } from "~/api/types";

type DiffLine = { kind: "add" | "del" | "ctx" | "hunk"; text: string };

function parseUnified(unified: string): DiffLine[] {
  const lines = unified.split("\n");
  if (!lines.some((line) => line.startsWith("@@"))) return lines.map((text) => ({ kind: "add", text }));
  const out: DiffLine[] = [];
  // Inside a hunk "--- " is a deleted line that begins with "-- ", such as a SQL comment.
  let inHunk = false;
  for (const line of lines) {
    if (line.startsWith("diff --git")) inHunk = false;
    else if (line.startsWith("@@")) {
      inHunk = true;
      out.push({ kind: "hunk", text: line });
    } else if (!inHunk && /^(--- |\+\+\+ |index )/.test(line)) continue;
    else if (line.startsWith("+")) out.push({ kind: "add", text: line.slice(1) });
    else if (line.startsWith("-")) out.push({ kind: "del", text: line.slice(1) });
    else out.push({ kind: "ctx", text: line.startsWith(" ") ? line.slice(1) : line });
  }
  return out;
}

function lineDiff(oldText: string, newText: string): DiffLine[] {
  const a = oldText.split("\n");
  const b = newText.split("\n");
  if (a.length * b.length > 4_000_000) {
    return [...a.map((text) => ({ kind: "del" as const, text })), ...b.map((text) => ({ kind: "add" as const, text }))];
  }
  const dp: number[][] = Array.from({ length: a.length + 1 }, () => new Array<number>(b.length + 1).fill(0));
  for (let i = a.length - 1; i >= 0; i--)
    for (let j = b.length - 1; j >= 0; j--) dp[i]![j] = a[i] === b[j] ? dp[i + 1]![j + 1]! + 1 : Math.max(dp[i + 1]![j]!, dp[i]![j + 1]!);
  const out: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i] === b[j]) {
      out.push({ kind: "ctx", text: a[i]! });
      i++;
      j++;
    } else if (dp[i + 1]![j]! >= dp[i]![j + 1]!) out.push({ kind: "del", text: a[i++]! });
    else out.push({ kind: "add", text: b[j++]! });
  }
  while (i < a.length) out.push({ kind: "del", text: a[i++]! });
  while (j < b.length) out.push({ kind: "add", text: b[j++]! });
  return out;
}

export function diffStats(content: ToolContent[]) {
  let additions = 0;
  let deletions = 0;
  for (const block of content) {
    if (block.type === "omitted") {
      for (const file of block.files) {
        additions += file.additions;
        deletions += file.deletions;
      }
    }
    if (block.type !== "diff") continue;
    for (const line of diffLines(block)) {
      if (line.kind === "add") additions++;
      if (line.kind === "del") deletions++;
    }
  }
  return { additions, deletions };
}

export function diffLines(block: Extract<ToolContent, { type: "diff" }>) {
  if (block.unified) return parseUnified(block.unified);
  if (block.oldText === null) return (block.newText ?? "").split("\n").map((text) => ({ kind: "add" as const, text }));
  return lineDiff(block.oldText, block.newText ?? "");
}
