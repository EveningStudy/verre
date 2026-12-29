import type { ToolContent } from "~/api/types";

type DiffLine = { kind: "add" | "del" | "ctx" | "hunk"; text: string };
type Counts = { additions: number; deletions: number };

// Keep the same 4M-cell cutoff as crates/verre-core/src/collapsed.rs so a
// collapsed row shows the same counts before and after its body arrives.
const MAX_DIFF_CELLS = 4_000_000;
const statsCache = new WeakMap<ToolContent, Counts>();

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

function unifiedStats(unified: string): Counts {
  const lines = unified.split("\n");
  if (!lines.some((line) => line.startsWith("@@"))) {
    return { additions: lines.length, deletions: 0 };
  }
  let additions = 0;
  let deletions = 0;
  let inHunk = false;
  for (const line of lines) {
    if (line.startsWith("diff --git")) inHunk = false;
    else if (line.startsWith("@@")) inHunk = true;
    else if (!inHunk && /^(--- |\+\+\+ |index )/.test(line)) continue;
    else if (line.startsWith("+")) additions++;
    else if (line.startsWith("-")) deletions++;
  }
  return { additions, deletions };
}

function trimAndIntern(a: string[], b: string[]) {
  let head = 0;
  const minLen = Math.min(a.length, b.length);
  while (head < minLen && a[head] === b[head]) head++;
  let aEnd = a.length;
  let bEnd = b.length;
  while (aEnd > head && bEnd > head && a[aEnd - 1] === b[bEnd - 1]) {
    aEnd--;
    bEnd--;
  }
  const m = aEnd - head;
  const n = bEnd - head;
  if (m === 0 || n === 0) return { head, aEnd, bEnd, m, n, aIds: null, bIds: null };
  const ids = new Map<string, number>();
  const aIds = new Int32Array(m);
  for (let i = 0; i < m; i++) {
    const line = a[head + i]!;
    let id = ids.get(line);
    if (id === undefined) {
      id = ids.size;
      ids.set(line, id);
    }
    aIds[i] = id;
  }
  const bIds = new Int32Array(n);
  for (let j = 0; j < n; j++) {
    const id = ids.get(b[head + j]!);
    bIds[j] = id === undefined ? -1 : id;
  }
  return { head, aEnd, bEnd, m, n, aIds, bIds };
}

function lcsLength(aIds: Int32Array, bIds: Int32Array): number {
  const short = aIds.length <= bIds.length ? aIds : bIds;
  const long = aIds.length <= bIds.length ? bIds : aIds;
  const sLen = short.length;
  const lLen = long.length;
  const row = new Uint16Array(sLen + 1);
  for (let i = 0; i < lLen; i++) {
    const li = long[i]!;
    if (li === -1) continue;
    let diagonal = 0;
    for (let j = 0; j < sLen; j++) {
      const above = row[j + 1]!;
      const left = row[j]!;
      row[j + 1] = li === short[j]! ? diagonal + 1 : above >= left ? above : left;
      diagonal = above;
    }
  }
  return row[sLen]!;
}

function lineDiff(oldText: string, newText: string): DiffLine[] {
  const a = oldText.split("\n");
  const b = newText.split("\n");
  if (a.length * b.length > MAX_DIFF_CELLS) {
    return [...a.map((text) => ({ kind: "del" as const, text })), ...b.map((text) => ({ kind: "add" as const, text }))];
  }
  const { head, aEnd, bEnd, m, n, aIds, bIds } = trimAndIntern(a, b);
  const out: DiffLine[] = [];
  for (let k = 0; k < head; k++) out.push({ kind: "ctx", text: a[k]! });
  if (m === 0) {
    for (let j = head; j < bEnd; j++) out.push({ kind: "add", text: b[j]! });
  } else if (n === 0) {
    for (let i = head; i < aEnd; i++) out.push({ kind: "del", text: a[i]! });
  } else {
    const stride = n + 1;
    const dp = new Uint16Array((m + 1) * stride);
    for (let i = m - 1; i >= 0; i--) {
      const row = i * stride;
      const next = (i + 1) * stride;
      const ai = aIds![i]!;
      for (let j = n - 1; j >= 0; j--) {
        if (ai === bIds![j]!) {
          dp[row + j] = dp[next + j + 1]! + 1;
        } else {
          const down = dp[next + j]!;
          const right = dp[row + j + 1]!;
          dp[row + j] = down >= right ? down : right;
        }
      }
    }
    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      if (aIds![i]! === bIds![j]!) {
        out.push({ kind: "ctx", text: a[head + i]! });
        i++;
        j++;
      } else if (dp[(i + 1) * stride + j]! >= dp[i * stride + j + 1]!) {
        out.push({ kind: "del", text: a[head + i++]! });
      } else {
        out.push({ kind: "add", text: b[head + j++]! });
      }
    }
    while (i < m) out.push({ kind: "del", text: a[head + i++]! });
    while (j < n) out.push({ kind: "add", text: b[head + j++]! });
  }
  for (let k = aEnd; k < a.length; k++) out.push({ kind: "ctx", text: a[k]! });
  return out;
}

function blockStats(block: ToolContent): Counts {
  const cached = statsCache.get(block);
  if (cached) return cached;
  let result: Counts;
  if (block.type === "omitted") {
    let additions = 0;
    let deletions = 0;
    for (const file of block.files) {
      additions += file.additions;
      deletions += file.deletions;
    }
    result = { additions, deletions };
  } else if (block.type !== "diff") {
    result = { additions: 0, deletions: 0 };
  } else if (block.unified) {
    result = unifiedStats(block.unified);
  } else if (block.oldText === null) {
    const text = block.newText ?? "";
    let count = 1;
    for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) count++;
    result = { additions: count, deletions: 0 };
  } else {
    const a = block.oldText.split("\n");
    const b = (block.newText ?? "").split("\n");
    if (a.length * b.length > MAX_DIFF_CELLS) {
      result = { additions: b.length, deletions: a.length };
    } else {
      const { m, n, aIds, bIds } = trimAndIntern(a, b);
      const lcs = m === 0 || n === 0 ? 0 : lcsLength(aIds!, bIds!);
      result = { additions: n - lcs, deletions: m - lcs };
    }
  }
  statsCache.set(block, result);
  return result;
}

export function diffStats(content: ToolContent[]) {
  let additions = 0;
  let deletions = 0;
  for (const block of content) {
    const stats = blockStats(block);
    additions += stats.additions;
    deletions += stats.deletions;
  }
  return { additions, deletions };
}

export function diffLines(block: Extract<ToolContent, { type: "diff" }>) {
  if (block.unified) return parseUnified(block.unified);
  if (block.oldText === null) return (block.newText ?? "").split("\n").map((text) => ({ kind: "add" as const, text }));
  return lineDiff(block.oldText, block.newText ?? "");
}
