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

/** One draft of two, the first above the second. */
export function joinDrafts<A>(
  first: { text: string; mentioned: string[]; attachments: A[] },
  second: { text: string; mentioned: string[]; attachments: A[] },
) {
  return {
    text: [first.text, second.text].filter((part) => part.trim()).join("\n\n"),
    attachments: [...first.attachments, ...second.attachments],
    mentioned: [...new Set([...first.mentioned, ...second.mentioned])],
  };
}

export interface DraftAttachment {
  id: number;
  mimeType: string;
  size: number;
  /** What the composer shows. Empty until a restored image has been read back from the core. */
  url: string;
  /** The core's id for the image. Missing until its upload is done. */
  ref?: string;
  blob?: Blob;
}

type StoredAttachment = Required<Pick<DraftAttachment, "ref" | "mimeType" | "size">>;

export interface StoredDraft<Pending = unknown> {
  text: string;
  mentioned: string[];
  attachments?: StoredAttachment[];
  /** Images that were not uploaded when the draft was saved, so they cannot come back. */
  images?: number;
  pending?: Pending;
}

/** What of a draft outlives the page, or null when nothing of it would. */
export function storeDraft<Pending>(
  draft: { text: string; mentioned: string[]; attachments: DraftAttachment[] } | undefined,
  pending?: Pending,
): StoredDraft<Pending> | null {
  if (!draft) return null;
  const attachments = draft.attachments.flatMap(({ ref, mimeType, size }) => (ref ? [{ ref, mimeType, size }] : []));
  if (!draft.text && !attachments.length) return null;
  const images = draft.attachments.length - attachments.length;
  return {
    text: draft.text,
    mentioned: draft.mentioned,
    ...(pending ? { pending } : {}),
    ...(attachments.length ? { attachments } : {}),
    ...(images ? { images } : {}),
  };
}

/** Reads back a stored draft, leaving out whatever does not have the expected shape. */
export function readStoredDraft<Pending>(entry: StoredDraft<Pending> | null | undefined): StoredDraft<Pending> | null {
  if (!entry || typeof entry.text !== "string") return null;
  const attachments = Array.isArray(entry.attachments)
    ? entry.attachments.filter((item) => typeof item?.ref === "string" && typeof item.mimeType === "string" && typeof item.size === "number")
    : [];
  if (!entry.text && !attachments.length) return null;
  return {
    text: entry.text,
    mentioned: Array.isArray(entry.mentioned) ? entry.mentioned.filter((path) => typeof path === "string") : [],
    ...(entry.pending ? { pending: entry.pending } : {}),
    ...(attachments.length ? { attachments } : {}),
    ...(typeof entry.images === "number" && entry.images > 0 ? { images: entry.images } : {}),
  };
}
