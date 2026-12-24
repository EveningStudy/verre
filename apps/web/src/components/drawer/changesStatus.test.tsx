import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import { RpcFailure } from "~/api/protocol";

const request = vi.fn();
const api = { request };
vi.mock("~/api/client", () => ({ client: () => api, connection: () => api, isMock: false }));
vi.mock("./DrawerHeader", () => ({ DrawerHeader: () => null }));

vi.hoisted(() => {
  const storage = { getItem: () => null, setItem: () => undefined, removeItem: () => undefined };
  const listen = () => undefined;
  Object.assign(globalThis, {
    window: globalThis,
    addEventListener: listen,
    matchMedia: () => ({ matches: false, addEventListener: listen }),
    localStorage: storage,
    sessionStorage: storage,
    location: { search: "?lang=en", pathname: "/", hash: "", protocol: "http:", hostname: "localhost" },
    history: { state: null, replaceState: listen },
    document: {
      addEventListener: listen,
      querySelector: () => null,
      documentElement: { dataset: {}, classList: { toggle: listen }, style: { setProperty: listen, removeProperty: listen } },
    },
  });
});

const { actions, useStore } = await import("~/state/store");
const { ChangesPanel } = await import("./ChangesPanel");

const panel = () => {
  // A static render reads the store's initial state.
  Object.assign(useStore.getInitialState(), useStore.getState());
  return renderToStaticMarkup(<ChangesPanel threadId="thread" />);
};
const status = (files: string[]) => ({
  isRepo: true, root: "/repo", branch: "main", dirty: files.length > 0,
  files: files.map((path) => ({ path, status: "modified", additions: 1, deletions: 0 })),
});

beforeEach(() => {
  useStore.setState({ threads: { thread: { id: "thread", cwd: "/repo" } }, gitStatus: {}, gitStatusErrors: {} } as never);
});

it("says why the Git status could not be read instead of showing no changes", async () => {
  request.mockRejectedValueOnce(new RpcFailure("internal", "Git command timed out"));
  await actions.refreshGitStatus("/repo");
  expect(panel()).toContain("Git command timed out");
  expect(panel()).not.toContain("No edited files");
});

it("keeps the last known changes beside the error until a read succeeds", async () => {
  request.mockResolvedValueOnce(status(["src/a.ts"]));
  await actions.refreshGitStatus("/repo");
  request.mockRejectedValueOnce(new RpcFailure("internal", "Could not read Git status"));
  await actions.refreshGitStatus("/repo");
  expect(panel()).toContain("a.ts");
  expect(panel()).toContain("Could not read Git status");

  request.mockResolvedValueOnce(status([]));
  await actions.refreshGitStatus("/repo");
  expect(panel()).toContain("Working tree is clean.");
  expect(panel()).not.toContain("Could not read Git status");
});
