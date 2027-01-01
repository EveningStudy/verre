import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import type { ThreadSummary } from "~/api/types";

vi.hoisted(() => {
  const storage = { getItem: () => null, setItem: () => undefined, removeItem: () => undefined };
  const listen = () => undefined;
  Object.assign(globalThis, {
    window: globalThis,
    addEventListener: listen,
    matchMedia: () => ({ matches: false, addEventListener: listen, removeEventListener: listen }),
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
vi.mock("~/api/client", () => ({ client: () => ({ request: vi.fn() }), connection: () => ({}), authApi: () => ({}), isMock: false }));
// The window chrome reads the desktop shell through a browser-only store.
vi.mock("../WindowChrome", () => ({ useHeaderChromeClass: () => "", useSidebarBrand: () => false, useWindowDragProps: () => ({}) }));

const { compareActive, useStore } = await import("~/state/store");
const { usePrefs } = await import("~/state/prefs");
const { SidebarContent } = await import("./Sidebar");

const thread = (id: string, patch: Partial<ThreadSummary> = {}) =>
  ({
    id, agentId: "codex", nativeId: id, title: id, cwd: "/repo", createdAt: 1, updatedAt: 1, source: "verre",
    status: "idle", resumable: true, childCount: 0, archived: false, pinned: false, internal: false, ...patch,
  }) as ThreadSummary;
const project = { path: "/repo", name: "repo", exists: true, pinned: false, hidden: false, added: true, threadCount: 1, rootThreadCount: 1, rootThreadCountWithInternal: 1, lastActivityAt: 1, lastRootActivityAt: 1 };

const sidebar = () => {
  Object.assign(useStore.getInitialState(), useStore.getState());
  Object.assign(usePrefs.getInitialState(), usePrefs.getState());
  return renderToStaticMarkup(<SidebarContent />);
};

beforeEach(() => {
  useStore.setState({ threadsLoaded: true, threads: {}, projects: [], settings: null } as never);
});

it("says hidden projects are only hidden", () => {
  useStore.setState({ projects: [{ ...project, hidden: true }], threads: { a: thread("a") } } as never);
  const html = sidebar();
  expect(html).toContain("Your projects are hidden, not removed.");
  expect(html).not.toContain("No projects yet");
});

it("says chats of turned-off agents are hidden", () => {
  useStore.setState({ projects: [project], threads: { a: thread("a") }, settings: { agents: { codex: { enabled: false } } } } as never);
  const html = sidebar();
  expect(html).toContain("Chats of turned-off agents are hidden.");
  expect(html).not.toContain("No projects yet");
});

it("keeps an added project whose chats are all archived", () => {
  const state = (added: boolean) => useStore.setState({ projects: [{ ...project, added }], threads: { a: thread("a", { archived: true }) } } as never);
  state(true);
  expect(sidebar()).toContain("No threads");
  state(false);
  expect(sidebar()).not.toContain('title="/repo"');
});

it("keeps the chats of a removed worktree with their repository", () => {
  const app = { ...project, path: "/app", name: "app", added: false };
  const lost = { ...project, path: "/app-fix", name: "app-fix", added: false, worktreeOf: "/app", branch: "fix" };
  useStore.setState({ projects: [app, lost], threads: { a: thread("a", { cwd: "/app-fix", updatedAt: Date.now() }) } } as never);
  const html = sidebar();
  expect(html).toContain('title="/app"');
  expect(html).not.toContain('title="/app-fix"');
  expect(html).toContain('aria-label="fix"');
});

it("still says there are no projects when there are none", () => {
  expect(sidebar()).toContain("No projects yet");
});

it("offers to load only sessions the project listing can return", () => {
  const filters = useStore.getState().filters;
  const html = (totals: Partial<typeof project>) => {
    useStore.setState({ projects: [{ ...project, pinned: true, threadCount: 5, ...totals }], threads: { a: thread("a", { childCount: 4 }) }, filters: { ...filters, showInternal: true } } as never);
    return sidebar();
  };
  const own = html({});
  expect(own).not.toContain("Load 4 more");
  expect(own).toContain('aria-label="Show linked sessions"');
  expect(own).not.toContain("pointer-coarse:inline-flex");
  expect(html({ rootThreadCountWithInternal: 3 })).toContain("Load 2 more");
  useStore.setState({ filters } as never);
});

it("keeps working threads in place while their output streams", () => {
  const older = thread("older", { status: "running", createdAt: 1, updatedAt: 50 });
  const newer = thread("newer", { status: "running", createdAt: 2, updatedAt: 10 });
  expect([older, newer].sort(compareActive).map((entry) => entry.id)).toEqual(["newer", "older"]);
});
