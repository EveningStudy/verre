import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ServerEvent } from "~/api/types";

let deliver: (event: ServerEvent) => void = () => undefined;
const request = vi.fn();
const api = {
  request,
  start: () => undefined,
  status: () => "open",
  onStatus: () => () => undefined,
  onEvent: (listener: typeof deliver) => {
    deliver = listener;
    return () => undefined;
  },
};
vi.mock("~/api/client", () => ({ client: () => api, connection: () => api, isMock: false }));

vi.hoisted(() => {
  const storage = { getItem: () => null, setItem: () => undefined, removeItem: () => undefined };
  const listen = () => undefined;
  Object.assign(globalThis, {
    window: globalThis,
    addEventListener: listen,
    matchMedia: () => ({ matches: false, addEventListener: listen }),
    localStorage: storage,
    sessionStorage: storage,
    location: { search: "", pathname: "/", hash: "", protocol: "http:", hostname: "localhost" },
    history: { state: null, replaceState: listen },
    document: {
      addEventListener: listen,
      querySelector: () => null,
      documentElement: { dataset: {}, classList: { toggle: listen }, style: { setProperty: listen, removeProperty: listen } },
    },
  });
});

const { startSync, useStore } = await import("./store");

const ROUND_TRIP = 200;
const EVENT_EVERY = 30;
let seq = 1;
const summary = { id: "thread", agentId: "fake", status: "running", childCount: 0 };
const answer = () => ({ id: "answer", ordinal: 1, type: "agent_message", streaming: true, text: "x".repeat(seq) });
const opened = () => useStore.getState().open.thread!;
const opens = () => request.mock.calls.filter(([method]) => method === "threads.open").length;
const stream = () => {
  seq += 1;
  deliver({ event: "thread.event", data: { threadId: "thread", seq, event: { type: "text_delta", itemId: "answer", delta: "x" } } });
};

startSync();
beforeEach(() => {
  vi.useFakeTimers();
  request.mockImplementation(async (method: string) => {
    if (method !== "threads.open") return {};
    await new Promise((resolve) => setTimeout(resolve, ROUND_TRIP));
    return { thread: summary, items: [answer()], hasMore: false, seq, options: [], commands: [], usage: null };
  });
  useStore.setState({ open: { thread: { summary, items: [answer()], seq, sideAnswers: [] } } } as never);
});
afterEach(() => vi.useRealTimers());

it("catches up after missed events while the answer keeps streaming", async () => {
  stream();
  expect(opened().seq).toBe(seq);

  seq += 5;
  let caughtUpAfter = 0;
  for (let i = 1; i <= 100; i++) {
    stream();
    await vi.advanceTimersByTimeAsync(EVENT_EVERY);
    if (!caughtUpAfter && opened().seq === seq) caughtUpAfter = i;
  }

  expect(opens()).toBe(1);
  expect(caughtUpAfter).toBeGreaterThan(0);
  expect(caughtUpAfter).toBeLessThanOrEqual(Math.ceil(ROUND_TRIP / EVENT_EVERY) + 1);
  expect(opened().items).toEqual([answer()]);

  seq += 5;
  stream();
  await vi.advanceTimersByTimeAsync(ROUND_TRIP);
  expect(opens()).toBe(2);
  expect(opened().items).toEqual([answer()]);
});
