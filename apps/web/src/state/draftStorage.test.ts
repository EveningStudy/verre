import { describe, expect, it } from "vitest";
import { joinDrafts, keepRecentDrafts, MAX_LOCAL_DRAFT_BYTES, MAX_LOCAL_DRAFTS, MAX_LOCAL_DRAFTS_TOTAL_BYTES, readStoredDraft, storeDraft, storedEntryBytes } from "./draftStorage";

const draft = (size: number) => ({ text: "x".repeat(size), mentioned: [] as string[] });

describe("keepRecentDrafts", () => {
  it("keeps small drafts in their order", () => {
    const entries: [string, ReturnType<typeof draft>][] = [["a", draft(10)], ["b", draft(10)]];
    expect(keepRecentDrafts(entries).map(([key]) => key)).toEqual(["a", "b"]);
  });

  it("drops a draft too large on its own without pushing out the others", () => {
    const kept = keepRecentDrafts([["old", draft(10)], ["huge", draft(MAX_LOCAL_DRAFT_BYTES)]]);
    expect(kept.map(([key]) => key)).toEqual(["old"]);
  });

  it("keeps a long pasted draft that the old 64 KB limit lost", () => {
    expect(keepRecentDrafts([["long", draft(100_000)]]).map(([key]) => key)).toEqual(["long"]);
  });

  it("prefers the most recent drafts when the total is full", () => {
    const size = Math.floor(MAX_LOCAL_DRAFT_BYTES * 0.9);
    const entries = Array.from({ length: 6 }, (_, index): [string, ReturnType<typeof draft>] => [`d${index}`, draft(size)]);
    const kept = keepRecentDrafts(entries).map(([key]) => key);
    expect(kept.at(-1)).toBe("d5");
    expect(kept).not.toContain("d0");
    const total = 2 + kept.reduce((sum, key) => sum + storedEntryBytes(key, draft(size)), 0);
    expect(total).toBeLessThanOrEqual(MAX_LOCAL_DRAFTS_TOTAL_BYTES);
  });

  it("keeps at most the newest drafts by count", () => {
    const entries = Array.from({ length: MAX_LOCAL_DRAFTS + 5 }, (_, index): [string, ReturnType<typeof draft>] => [`d${index}`, draft(1)]);
    const kept = keepRecentDrafts(entries);
    expect(kept).toHaveLength(MAX_LOCAL_DRAFTS);
    expect(kept[0]?.[0]).toBe("d5");
  });

  it("counts UTF-8 bytes, not characters", () => {
    expect(storedEntryBytes("k", "汉")).toBe(storedEntryBytes("k", "a") + 2);
  });
});

describe("stored images", () => {
  const uploaded = { id: 1, ref: "a", mimeType: "image/png", size: 3, url: "blob:1", blob: new Blob(["png"]) };
  const uploading = { id: 2, mimeType: "image/png", size: 3, url: "blob:2" };

  it("keeps references to uploaded images and counts the others", () => {
    const stored = storeDraft({ text: "hi", mentioned: [], attachments: [uploaded, uploading] });
    expect(stored).toEqual({ text: "hi", mentioned: [], attachments: [{ ref: "a", mimeType: "image/png", size: 3 }], images: 1 });
    expect(readStoredDraft(stored)).toEqual(stored);
  });

  it("keeps a draft that is only an uploaded image", () => {
    expect(storeDraft({ text: "", mentioned: [], attachments: [uploaded] })).not.toBeNull();
    expect(storeDraft({ text: "", mentioned: [], attachments: [uploading] })).toBeNull();
    expect(storeDraft({ text: "", mentioned: ["a"], attachments: [] })).toBeNull();
    expect(storeDraft(undefined)).toBeNull();
  });

  it("reads drafts saved before images were kept and ignores malformed ones", () => {
    const old = { text: "hi", mentioned: [], images: 2 };
    expect(readStoredDraft(old)).toEqual(old);
    expect(readStoredDraft({ text: "hi", mentioned: null, attachments: [{ ref: 1 }, null] } as never)).toEqual({ text: "hi", mentioned: [] });
    expect(readStoredDraft({ text: "" } as never)).toBeNull();
    expect(readStoredDraft(null)).toBeNull();
  });
});

describe("joinDrafts", () => {
  it("puts a returned message above what was typed since", () => {
    const sent = { text: "First", mentioned: ["a.ts"], attachments: [1] };
    const typed = { text: "Second", mentioned: ["a.ts", "b.ts"], attachments: [2] };
    expect(joinDrafts(sent, typed)).toEqual({ text: "First\n\nSecond", mentioned: ["a.ts", "b.ts"], attachments: [1, 2] });
    expect(joinDrafts(sent, { text: " ", mentioned: [], attachments: [] }).text).toBe("First");
  });
});
