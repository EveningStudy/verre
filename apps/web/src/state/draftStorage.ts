export const MAX_LOCAL_DRAFTS = 50;
export const MAX_LOCAL_DRAFT_BYTES = 262_144;
export const MAX_LOCAL_DRAFTS_TOTAL_BYTES = 1_048_576;

const encoder = new TextEncoder();

/** The UTF-8 size one entry adds to the stored JSON object. */
export function storedEntryBytes(key: string, value: unknown) {
  return encoder.encode(JSON.stringify(key)).length + encoder.encode(JSON.stringify(value)).length + 2;
}

/** Keeps the most recent drafts (last in `entries`) that fit the count and size limits, in their
 * original order. A draft too large on its own is dropped rather than pushing others out. */
export function keepRecentDrafts<T>(entries: [string, T][]): [string, T][] {
  const kept: [string, T][] = [];
  let total = 2;
  for (const [key, value] of [...entries].reverse()) {
    if (kept.length >= MAX_LOCAL_DRAFTS) break;
    const bytes = storedEntryBytes(key, value);
    if (bytes > MAX_LOCAL_DRAFT_BYTES || total + bytes > MAX_LOCAL_DRAFTS_TOTAL_BYTES) continue;
    total += bytes;
    kept.push([key, value]);
  }
  return kept.reverse();
}
