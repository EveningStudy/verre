import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ConnectionStatus } from "~/api/protocol";
import type { ServerEvent, ThreadSummary } from "~/api/types";

const { api, stopped } = vi.hoisted(() => ({
  api: {
    state: "closed" as string,
    active: [] as unknown[],
    prefs: {} as Record<string, unknown>,
    events: new Set<(event: unknown) => void>(),
    statuses: new Set<(status: string) => void>(),
    presence: [] as unknown[],
  },
  stopped: [] as string[],
}));

vi.mock("~/api/client", () => ({
  closeConnection: (id: string) => stopped.push(id),
  connection: () => ({
    start: () => undefined,
    status: () => api.state,
    onEvent: (listener: (event: unknown) => void) => (api.events.add(listener), () => api.events.delete(listener)),
    onStatus: (listener: (status: string) => void) => (api.statuses.add(listener), () => api.statuses.delete(listener)),
    request: async (method: string, params: { prefs?: Record<string, unknown> }) => {
      if (method === "threads.active") return { threads: api.active };
      if (method === "prefs.get") return { prefs: api.prefs };
      if (method === "prefs.set") api.prefs = params.prefs!;
      if (method === "app.presence") api.presence.push(params);
      return {};
    },
  }),
}));

import { setHosts, useHosts, watchHosts } from "./hosts";

const HOST = { id: "a1b2c3d4e5f60718", name: "server", address: "https://server.example" };

const thread = (id: string, status: ThreadSummary["status"], more: Partial<ThreadSummary> = {}) =>
  ({ id, status, agentId: "claude", title: id, parent: null, archived: false, unseenFailureId: null, source: "verre", origin: null, ...more }) as ThreadSummary;

const emit = (event: string, data: unknown) => {
  for (const listener of api.events) listener({ event, data } as ServerEvent);
};
const become = async (status: ConnectionStatus) => {
  api.state = status;
  for (const listener of api.statuses) listener(status);
  await new Promise((resolve) => setTimeout(resolve, 5));
};
const activity = () => useHosts.getState().activity[HOST.id];

describe("watching a host in the background", () => {
  const alerts: string[] = [];

  beforeEach(async () => {
    setHosts([]);
    alerts.length = 0;
    Object.assign(api, { state: "closed", active: [], prefs: { theme: "dark" }, presence: [] });
    watchHosts({ alert: (item, kind, host) => alerts.push(`${kind}:${item.id}:${host}`), unread: () => undefined });
  });

  it("counts what waits without announcing what was already there", async () => {
    api.active = [thread("ask", "awaiting_input"), thread("run", "running")];
    api.prefs = { unreadCompleted: { done: true } };
    setHosts([HOST]);
    await become("open");
    expect(activity()).toEqual({ connection: "open", awaiting: 1, unread: 1 });
    expect(alerts).toEqual([]);
    expect(api.presence).toEqual([{ visible: false }]);
  });

  it("announces questions, failures and completions once", async () => {
    setHosts([HOST]);
    await become("open");
    emit("threads.upserted", { threads: [thread("a", "running")] });
    emit("threads.upserted", { threads: [thread("a", "awaiting_input")] });
    emit("threads.upserted", { threads: [thread("a", "awaiting_input")] });
    emit("threads.upserted", { threads: [thread("b", "error", { unseenFailureId: "f" })] });
    emit("threads.upserted", { threads: [thread("a", "idle")] });
    emit("thread.completed", { thread: thread("a", "idle") });
    expect(alerts).toEqual([`input:a:${HOST.id}`, `error:b:${HOST.id}`, `complete:a:${HOST.id}`]);
    expect(activity()).toMatchObject({ awaiting: 0, unread: 1 });
    await vi.waitFor(() => expect(api.prefs).toEqual({ theme: "dark", unreadCompleted: { a: true } }));
  });

  it("ignores child, archived and unlisted threads", async () => {
    setHosts([HOST]);
    await become("open");
    emit("threads.upserted", { threads: [thread("child", "awaiting_input", { parent: { threadId: "a" } as never })] });
    emit("thread.completed", { thread: thread("old", "idle", { archived: true }) });
    emit("thread.completed", { thread: thread("cloud", "idle", { agentId: "codex", source: "cloud" }) });
    expect(alerts).toEqual([]);
    expect(activity()).toMatchObject({ awaiting: 0, unread: 0 });
  });

  it("catches up on what finished or asked while the connection was down", async () => {
    api.active = [thread("a", "running"), thread("b", "running")];
    setHosts([HOST]);
    await become("open");
    await become("closed");
    expect(activity()?.connection).toBe("closed");
    api.active = [thread("b", "awaiting_input")];
    await become("open");
    expect(alerts.sort()).toEqual([`complete:a:${HOST.id}`, `input:b:${HOST.id}`]);
  });

  it("stops following a host that was removed", async () => {
    setHosts([HOST]);
    await become("open");
    setHosts([]);
    expect(stopped).toContain(HOST.id);
    expect(activity()).toBeUndefined();
    expect(api.events.size).toBe(0);
  });
});
