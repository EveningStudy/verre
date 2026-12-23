import { describe, expect, it } from "vitest";
import { type FollowMode, shouldAutoLoadOlder, shouldPrefillLatest } from "./timelineScroll";

describe("shouldAutoLoadOlder", () => {
  const now = 1000;
  const shouldLoad = (mode: FollowMode, top: number, height: number, up = 0, down = 0) =>
    shouldAutoLoadOlder(mode, { scrollTop: top, clientHeight: 700, scrollHeight: height }, up, down, now, 600, 48);

  it("does not walk back history when the latest collapsed page fits the viewport", () => {
    expect(shouldLoad("following", 0, 700)).toBe(false);
    expect(shouldLoad("following", 0, 700, 1200)).toBe(false);
    expect(shouldLoad("following", 200, 900)).toBe(false);
  });

  it("does not prefetch older history when scrolling toward the latest page", () => {
    expect(shouldLoad("released", 20, 900, 600, 1200)).toBe(false);
    expect(shouldLoad("released", 20, 900, 600, 800)).toBe(false);
  });

  it("keeps the latest short window stable without new upward intent", () => {
    expect(shouldLoad("released", 0, 700)).toBe(false);
    expect(shouldLoad("released", 20, 725, 900)).toBe(false);
  });

  it("allows upward navigation even when the page has no scroll range", () => {
    expect(shouldLoad("released", 0, 700, 1200, 900)).toBe(true);
  });

  it("prefetches near the top but not beyond the prefetch distance", () => {
    expect(shouldLoad("released", 200, 3000)).toBe(true);
    expect(shouldLoad("released", 701, 3000, 1200)).toBe(false);
  });
});

describe("shouldPrefillLatest", () => {
  const short = { scrollHeight: 700, clientHeight: 700 };

  it("fills a byte-limited initial page without paging a full folded tail", () => {
    expect(shouldPrefillLatest(short, 8, 0)).toBe(true);
    expect(shouldPrefillLatest(short, 199, 1)).toBe(true);
    expect(shouldPrefillLatest(short, 200, 0)).toBe(false);
  });

  it("stops when the viewport fills or the bounded prefill budget is used", () => {
    expect(shouldPrefillLatest({ ...short, scrollHeight: 900 }, 8, 0)).toBe(false);
    expect(shouldPrefillLatest(short, 8, 3)).toBe(false);
  });
});
