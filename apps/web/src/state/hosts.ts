import { create } from "zustand";
import { closeConnection, connection } from "~/api/client";
import { hostId } from "~/api/hosts";
import type { ConnectionStatus } from "~/api/protocol";
import type { HostCheck, SavedHost, ServerEvent, ThreadSummary } from "~/api/types";
import type { NotificationKind } from "~/lib/notifications";
import { corePrefs, forgetCorePrefs } from "./corePrefs";
import { completionCounts, isExcludedCodexThread, needsThreadAttention, threadAttention, transitionKind } from "./threadState";

/** What a machine this window does not show has waiting for the user. */
export interface HostActivity {
  connection: ConnectionStatus;
  awaiting: number;
  unread: number;
}

interface HostsState {
  hosts: SavedHost[];
  loaded: boolean;
  /** Keyed by host id, with "" for the machine that serves this page. The shown one is absent. */
  activity: Record<string, HostActivity>;
  /** Why the shown host does not answer; null while it does. */
  check: HostCheck | null;
}

export const useHosts = create<HostsState>(() => ({ hosts: [], loaded: false, activity: {}, check: null }));

const NO_ACTIVITY: HostActivity = { connection: "connecting", awaiting: 0, unread: 0 };

export function useHostName() {
  return useHosts((s) => s.hosts.find((host) => host.id === hostId)?.name ?? null);
}

export function hostName(id: string | null) {
  return useHosts.getState().hosts.find((host) => host.id === id)?.name ?? null;
}

interface WatchHandlers {
  alert: (thread: ThreadSummary, kind: NotificationKind, host: string | null) => void;
  /** A thread finished on a machine the window does not show. */
  unread: () => void;
}

let handlers: WatchHandlers | null = null;

/** Follows a machine that is not on screen closely enough to count and announce its threads. */
export class HostWatch {
  private readonly threads = new Map<string, ThreadSummary>();
  private unread: Record<string, boolean> = {};
  private ready = false;
  private loads = 0;
  private readonly stops: (() => void)[];

  constructor(private readonly id: string | null) {
    const api = connection(id);
    this.stops = [
      api.onEvent((event) => this.handle(event)),
      api.onStatus((status) => {
        this.publish();
        if (status !== "open") return;
        // Without this the core would count the page as someone looking at it.
        void api.request("app.presence", { visible: false }).catch(() => undefined);
        void this.load().catch(() => undefined);
      }),
    ];
    this.publish();
  }

  stop() {
    for (const stop of this.stops) stop();
    const activity = { ...useHosts.getState().activity };
    delete activity[this.id ?? ""];
    useHosts.setState({ activity });
  }

  private async load() {
    const load = ++this.loads;
    const [active, prefs] = await Promise.all([connection(this.id).request("threads.active", {}), corePrefs(this.id).load()]);
    if (load !== this.loads) return;
    const missed = this.ready ? [...this.threads.values()].filter((thread) => thread.status === "running") : [];
    this.unread = { ...prefs?.unreadCompleted };
    const running = new Set(active.threads.map((thread) => thread.id));
    if (this.ready) this.merge(active.threads);
    this.threads.clear();
    for (const thread of active.threads) if (follows(thread)) this.threads.set(thread.id, thread);
    this.ready = true;
    // Its completion was announced while the connection was down.
    for (const thread of missed) if (!running.has(thread.id)) this.complete(thread);
    this.publish();
  }

  private handle(event: ServerEvent) {
    if (!this.ready) return;
    switch (event.event) {
      case "threads.upserted":
        this.merge(event.data.threads);
        break;
      case "thread.completed":
        this.complete(event.data.thread);
        break;
      case "threads.removed":
        this.forget(event.data.threadIds);
        break;
      default:
        return;
    }
    this.publish();
  }

  private merge(threads: ThreadSummary[]) {
    for (const thread of threads) {
      if (!follows(thread)) continue;
      const kind = transitionKind(this.threads.get(thread.id)?.status ?? "idle", thread);
      if (needsThreadAttention(thread)) this.threads.set(thread.id, thread);
      else this.threads.delete(thread.id);
      if (thread.archived) this.forget([thread.id]);
      if (kind) handlers?.alert(thread, kind, this.id);
    }
  }

  private complete(thread: ThreadSummary) {
    if (!completionCounts(thread)) return;
    if (!this.unread[thread.id]) {
      this.saveUnread({ ...this.unread, [thread.id]: true });
      handlers?.unread();
    }
    handlers?.alert(thread, "complete", this.id);
  }

  private forget(ids: string[]) {
    const kept = Object.fromEntries(Object.entries(this.unread).filter(([id]) => !ids.includes(id)));
    if (Object.keys(kept).length !== Object.keys(this.unread).length) this.saveUnread(kept);
    for (const id of ids) this.threads.delete(id);
  }

  private saveUnread(unread: Record<string, boolean>) {
    this.unread = unread;
    void corePrefs(this.id).save({ unreadCompleted: unread }).catch(() => undefined);
  }

  private publish() {
    const awaiting = [...this.threads.values()].filter((thread) => threadAttention(thread) === "input");
    const next: HostActivity = {
      connection: connection(this.id).status(),
      awaiting: awaiting.length,
      unread: Object.keys(this.unread).filter((id) => !awaiting.some((thread) => thread.id === id)).length,
    };
    const { activity } = useHosts.getState();
    const now = activity[this.id ?? ""];
    if (now && now.connection === next.connection && now.awaiting === next.awaiting && now.unread === next.unread) return;
    useHosts.setState({ activity: { ...activity, [this.id ?? ""]: next } });
  }
}

const follows = (thread: ThreadSummary) => !thread.parent && !isExcludedCodexThread(thread);

const watches = new Map<string, HostWatch>();

/** Call before the page's connections start, so the first status of each is seen. */
export function watchHosts(next: WatchHandlers) {
  handlers = next;
  if (hostId) new HostWatch(null);
}

/** Takes the saved hosts from the core and follows the ones this window does not show. */
export function setHosts(hosts: SavedHost[]) {
  useHosts.setState({ hosts, loaded: true });
  const wanted = new Set(hosts.map((host) => host.id));
  for (const [id, watch] of watches) {
    if (wanted.has(id)) continue;
    watch.stop();
    watches.delete(id);
    closeConnection(id);
    forgetCorePrefs(id);
  }
  for (const { id } of hosts) {
    if (id === hostId || watches.has(id)) continue;
    watches.set(id, new HostWatch(id));
    connection(id).start();
  }
  forgetStoredHosts(wanted);
}

const STORED_KEYS = ["verre:prefs", "verre:drafts", "verre:last-thread"];

function forgetStoredHosts(wanted: ReadonlySet<string>) {
  try {
    for (const key of Object.keys(localStorage)) {
      const base = STORED_KEYS.find((stored) => key.startsWith(`${stored}:`));
      if (base && !wanted.has(key.slice(base.length + 1))) localStorage.removeItem(key);
    }
  } catch {
    // Nothing is stored without persistent storage.
  }
}

export function activityOf(activity: Record<string, HostActivity>, id: string | null) {
  return activity[id ?? ""] ?? NO_ACTIVITY;
}

const CHECK_INTERVAL_MS = 5_000;
let checkedAt = 0;

/** Finds out why the shown host is not answering, so the window can say what to do about it. */
export async function checkShownHost(force = false) {
  if (!hostId || (!force && Date.now() - checkedAt < CHECK_INTERVAL_MS)) return;
  checkedAt = Date.now();
  const check = await connection(null).request("hosts.check", { id: hostId }).catch(() => null);
  if (connection(hostId).status() !== "open") useHosts.setState({ check });
}

export function shownHostAnswers() {
  checkedAt = 0;
  if (useHosts.getState().check) useHosts.setState({ check: null });
}

