import { afterEach, describe, expect, it } from "vitest";
import type { ThreadSummary } from "~/api/types";
import { computeBadgeState, DEFAULT_NOTIFICATION_SETTINGS, setBrowserBadge } from "./notifications";

function thread(id: string, overrides: Partial<ThreadSummary> = {}): ThreadSummary {
  return {
    id,
    agentId: "claude",
    nativeId: id,
    title: id,
    preview: null,
    cwd: null,
    createdAt: null,
    updatedAt: 1,
    source: "verre",
    origin: "verre",
    status: "idle",
    live: true,
    resumable: true,
    parent: null,
    childCount: 0,
    model: null,
    archived: false,
    pinned: false,
    internal: false,
    unseenFailureId: null,
    openQuestion: false,
    ...overrides,
  };
}

describe("computeBadgeState", () => {
  it("returns zero attention when badge is disabled", () => {
    const state = computeBadgeState(
      { a: thread("a", { status: "awaiting_input" }) },
      { a: true },
      { ...DEFAULT_NOTIFICATION_SETTINGS, badgeEnabled: false },
    );
    expect(state).toEqual({ count: 0, tone: "attention" });
  });

  it("uses attention tone for unread completed threads and skips archived or child threads", () => {
    const state = computeBadgeState(
      {
        done: thread("done"),
        archived: thread("archived", { archived: true }),
        child: thread("child", { parent: { threadId: "done", callId: null, confidence: "exact" } }),
      },
      { done: true, archived: true, child: true },
      DEFAULT_NOTIFICATION_SETTINGS,
    );
    expect(state).toEqual({ count: 1, tone: "attention" });
  });

  it("switches to input tone when any top-level thread awaits input and deduplicates counts", () => {
    const state = computeBadgeState(
      {
        waiting: thread("waiting", { status: "awaiting_input" }),
        done: thread("done"),
      },
      { waiting: true, done: true },
      DEFAULT_NOTIFICATION_SETTINGS,
    );
    expect(state).toEqual({ count: 2, tone: "input" });
  });

  it("counts only awaiting_input threads when badgeScope is needs_input", () => {
    const state = computeBadgeState(
      {
        waiting: thread("waiting", { status: "awaiting_input" }),
        done: thread("done"),
      },
      { done: true },
      { ...DEFAULT_NOTIFICATION_SETTINGS, badgeScope: "needs_input" },
    );
    expect(state).toEqual({ count: 1, tone: "input" });
  });
});

describe("setBrowserBadge", () => {
  afterEach(() => {
    setBrowserBadge(0);
    delete (globalThis as Record<string, unknown>).document;
  });

  it("sets, updates, and clears the browser favicon while restoring the original link", () => {
    interface FakeLink {
      rel: string;
      type: string;
      href: string;
      sizes: { value: string };
      removed: boolean;
      remove: () => void;
    }

    const headChildren: FakeLink[] = [];
    const makeLink = (href = ""): FakeLink => {
      const link: FakeLink = {
        rel: "icon",
        type: "",
        href,
        sizes: { value: "" },
        removed: false,
        remove() {
          const idx = headChildren.indexOf(link);
          if (idx >= 0) headChildren.splice(idx, 1);
          link.removed = true;
        },
      };
      return link;
    };

    const original = makeLink("/favicon.svg");
    headChildren.push(original);

    const drawnTexts: string[] = [];
    const gradient = { addColorStop() {} };
    const ctx = {
      save() {},
      restore() {},
      clip() {},
      beginPath() {},
      closePath() {},
      moveTo() {},
      arcTo() {},
      arc() {},
      fillRect() {},
      fill() {},
      stroke() {},
      drawImage() {},
      createLinearGradient: () => gradient,
      createRadialGradient: () => gradient,
      fillText(text: string) {
        drawnTexts.push(text);
      },
    };

    let renderSeq = 0;
    const fakeDocument = {
      head: {
        append(node: FakeLink) {
          node.removed = false;
          headChildren.push(node);
        },
      },
      querySelector(selector: string) {
        if (selector === 'link[rel="icon"]') {
          return headChildren.find((child) => child.rel === "icon") ?? null;
        }
        return null;
      },
      createElement(tag: string) {
        if (tag === "canvas") {
          return {
            width: 0,
            height: 0,
            getContext: () => ctx,
            toDataURL: () => `data:image/png;base64,badge-${++renderSeq}`,
          };
        }
        if (tag === "link") return makeLink();
        throw new Error(`unexpected tag ${tag}`);
      },
    };

    (globalThis as Record<string, unknown>).document = fakeDocument;

    setBrowserBadge(2, "attention");
    expect(headChildren).toHaveLength(1);
    expect(headChildren[0]).not.toBe(original);
    expect(headChildren[0]?.href).toBe("data:image/png;base64,badge-1");
    expect(drawnTexts).toEqual(["2"]);

    const activeBadgeLink = headChildren[0];
    setBrowserBadge(12, "input");
    expect(headChildren).toHaveLength(1);
    expect(headChildren[0]).toBe(activeBadgeLink);
    expect(headChildren[0]?.href).toBe("data:image/png;base64,badge-2");
    expect(drawnTexts).toEqual(["2", "9+"]);

    setBrowserBadge(0);
    expect(headChildren).toEqual([original]);
  });
});
