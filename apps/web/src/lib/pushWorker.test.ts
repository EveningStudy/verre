import { expect, it, vi } from "vitest";
import source from "../../public/sw.js?raw";

function worker() {
  const listeners: Record<string, (event: unknown) => void> = {};
  const showNotification = vi.fn(async (_title: string, _options: NotificationOptions & { renotify?: boolean }) => undefined);
  new Function("self", source)({
    addEventListener: (type: string, listener: (event: unknown) => void) => { listeners[type] = listener; },
    registration: { showNotification },
  });
  const push = (data: unknown) => listeners.push!({ data: { json: () => data }, waitUntil: () => undefined });
  return { push, shown: () => showNotification.mock.calls };
}

it("replaces a thread's notification and alerts again", () => {
  const { push, shown } = worker();
  push({ title: "Fix the build", body: "Finished", threadId: "claude:1" });
  push({ title: "Fix the build", body: "Needs your input", threadId: "claude:1" });

  expect(shown()).toHaveLength(2);
  for (const [title, options] of shown()) {
    expect(title).toBe("Fix the build");
    expect(options).toMatchObject({ tag: "claude:1", renotify: true });
  }
});

it("always has the tag that alerting again requires", () => {
  const { push, shown } = worker();
  push({ title: "Verre", body: "On", threadId: null });
  push({ threadId: "" });
  expect(shown()).toHaveLength(2);
  for (const [, options] of shown()) expect(options.tag).toBe("verre");
});
