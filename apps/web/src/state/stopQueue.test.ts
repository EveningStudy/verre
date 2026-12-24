import { beforeEach, expect, it, vi } from "vitest";
import type { QueuedMessage } from "~/api/types";

const request = vi.fn();
const api = { request };
vi.mock("~/api/client", () => ({ client: () => api, connection: () => api, isMock: false }));

vi.hoisted(() => {
  const storage = { getItem: () => null, setItem: () => undefined, removeItem: () => undefined };
  const listen = () => undefined;
  Object.assign(globalThis, {
    window: globalThis,
    addEventListener: listen,
    matchMedia: () => ({ matches: false, addEventListener: listen }),
    requestAnimationFrame: listen,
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

const { actions, useStore } = await import("./store");

const message = (id: string, text: string): QueuedMessage => ({ id, content: [{ type: "text", text }] });
let core: QueuedMessage[];
const draft = () => useStore.getState().drafts.thread?.text ?? "";
const interrupts = () => request.mock.calls.filter(([method]) => method === "threads.interrupt").length;

beforeEach(() => {
  core = [message("q:1", "first"), message("q:2", "second")];
  request.mockReset();
  request.mockImplementation(async (method: string, params: { queueId?: string }) => {
    if (method === "threads.interrupt") core = [];
    if (method !== "threads.cancelQueued") return {};
    const cancelled = core.find(({ id }) => id === params.queueId) ?? null;
    core = core.filter((entry) => entry !== cancelled);
    return { cancelled };
  });
  useStore.setState({ open: { thread: { queue: core } }, drafts: {} } as never);
});

it("returns queued messages to the composer in order when the turn is stopped", async () => {
  actions.updateDraft("thread", (current) => ({ ...current, text: "typing" }));
  await actions.interrupt("thread");
  expect(draft().split(/\n+/)).toEqual(["first", "second", "typing"]);
  expect(interrupts()).toBe(1);
});

it("does not return a message the agent already took", async () => {
  core = core.slice(1);
  await actions.interrupt("thread");
  expect(draft()).toBe("second");
});

it("returns a message once when it is cancelled and stopped at the same time", async () => {
  await Promise.all([actions.cancelQueued("thread", "q:1"), actions.interrupt("thread"), actions.interrupt("thread")]);
  expect(draft().match(/first/g)).toHaveLength(1);
  expect(draft().match(/second/g)).toHaveLength(1);
});

it("still stops the turn when a queued message cannot be taken back", async () => {
  const answer = request.getMockImplementation()!;
  request.mockImplementation(async (method: string, params: { queueId?: string }) => {
    if (params.queueId === "q:1") throw new Error("refused");
    return answer(method, params);
  });
  await actions.interrupt("thread");
  expect(draft()).toBe("second");
  expect(interrupts()).toBe(1);
});
