import type { Settings, ServerEvent } from "./types";
import type { ConnectionStatus, Method, Params, Result, StatusListener, Transport } from "./protocol";

const DEVICE_METHODS = /^(?:voice|prefs|push|remote|hosts)\.|^app\.(?:notify|setBadge|checkUpdate|installUpdate)$/;
const DEVICE_EVENTS = new Set<ServerEvent["event"]>(["voice.progress", "update.progress", "remote.updated", "hosts.updated", "app.navigate"]);
const DEVICE_SETTINGS = [
  "voice",
  "notifications",
  "notificationsEnabled",
  "closeToTray",
  "externalEditor",
  "remoteResume",
  "port",
] as const satisfies readonly (keyof Settings)[];

type Options = { signal?: AbortSignal };

/** Shows another host in this window. Threads, projects and agents come from the host; whatever
 * belongs to the computer in front of the user (voice, alerts, updates, preferences, pairing)
 * stays with the core that serves the page. */
export class HostTransport implements Transport {
  private statusListeners = new Set<StatusListener>();
  private current: ConnectionStatus = "closed";
  private everOpened = false;
  private info: Parameters<StatusListener>[1]["info"] = null;
  private hostSettings: Settings | null = null;

  constructor(
    private readonly device: Transport,
    private readonly host: Transport,
  ) {
    device.onStatus(() => this.update());
    host.onStatus((status, detail) => {
      // An open host that reports open again has asked for a reload of what it sent.
      if (status === "open" && this.current === "open") this.emit("open", detail);
      else this.update(detail.info);
    });
  }

  private update(info: Parameters<StatusListener>[1]["info"] = null) {
    if (info) this.info = info;
    const states = [this.device.status(), this.host.status()];
    const next = states.every((state) => state === "open") ? "open" : states.includes("closed") ? "closed" : "connecting";
    if (next === this.current) return;
    this.current = next;
    if (next === "open") {
      const reconnected = this.everOpened;
      this.everOpened = true;
      this.emit("open", { info: this.info, reconnected });
    } else {
      this.emit(next, { info: null, reconnected: false });
    }
  }

  private emit(...args: Parameters<StatusListener>) {
    for (const listener of this.statusListeners) listener(...args);
  }

  start() {
    this.device.start();
    this.host.start();
  }

  stop() {
    this.device.stop();
    this.host.stop();
  }

  status() {
    return this.current;
  }

  onStatus(listener: StatusListener) {
    this.statusListeners.add(listener);
    return () => {
      this.statusListeners.delete(listener);
    };
  }

  onEvent(listener: (event: ServerEvent) => void) {
    const stops = [
      this.device.onEvent((event) => DEVICE_EVENTS.has(event.event) && listener(event)),
      this.host.onEvent((event) => !DEVICE_EVENTS.has(event.event) && listener(event)),
    ];
    return () => {
      for (const stop of stops) stop();
    };
  }

  request<M extends Method>(method: M, params: Params<M>, options?: Options): Promise<Result<M>> {
    if (method === "settings.get") return this.settings({}, options) as Promise<Result<M>>;
    if (method === "settings.update") {
      const { patch } = params as Params<"settings.update">;
      return this.settings(patch as Record<string, unknown>, options) as Promise<Result<M>>;
    }
    return (DEVICE_METHODS.test(method) ? this.device : this.host).request(method, params, options);
  }

  /** One settings object of which each side keeps its own part. */
  private async settings(patch: Record<string, unknown>, options?: Options): Promise<Settings> {
    const own = new Set<string>(DEVICE_SETTINGS);
    const part = (side: Transport, belongs: (key: string) => boolean) => {
      const entries = Object.entries(patch).filter(([key]) => belongs(key));
      return entries.length
        ? side.request("settings.update", { patch: Object.fromEntries(entries) as never }, options)
        : side.request("settings.get", {}, options);
    };
    // Changing something of this device must not wait for a host that is offline.
    const known = Object.keys(patch).length > 0 && Object.keys(patch).every((key) => own.has(key)) ? this.hostSettings : null;
    const [host, device] = await Promise.all([
      known ?? part(this.host, (key) => !own.has(key)),
      part(this.device, (key) => own.has(key)),
    ]);
    this.hostSettings = host;
    return { ...host, ...(Object.fromEntries(DEVICE_SETTINGS.map((key) => [key, device[key]])) as Pick<Settings, (typeof DEVICE_SETTINGS)[number]>) };
  }
}
