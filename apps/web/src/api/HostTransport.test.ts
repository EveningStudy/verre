import { beforeEach, describe, expect, it, vi } from "vitest";
import { HostTransport } from "./HostTransport";
import type { ConnectionStatus, StatusListener, Transport } from "./protocol";
import type { AppInfo, ServerEvent } from "./types";

class FakeTransport implements Transport {
  state: ConnectionStatus = "closed";
  events = new Set<(event: ServerEvent) => void>();
  statuses = new Set<StatusListener>();
  requests: [string, unknown][] = [];
  answers: Record<string, unknown> = {};

  request = vi.fn((method: string, params: unknown) => {
    this.requests.push([method, params]);
    return method in this.answers ? Promise.resolve(this.answers[method]) : new Promise(() => undefined);
  }) as unknown as Transport["request"];
  onEvent(listener: (event: ServerEvent) => void) {
    this.events.add(listener);
    return () => void this.events.delete(listener);
  }
  onStatus(listener: StatusListener) {
    this.statuses.add(listener);
    return () => void this.statuses.delete(listener);
  }
  status() {
    return this.state;
  }
  start() {}
  stop() {}
  become(state: ConnectionStatus, info: Partial<AppInfo> | null = null, reconnected = false) {
    this.state = state;
    for (const listener of this.statuses) listener(state, { info: info as AppInfo | null, reconnected });
  }
  emit(event: string) {
    for (const listener of this.events) listener({ event, data: {} } as unknown as ServerEvent);
  }
}

describe("HostTransport", () => {
  let device: FakeTransport;
  let host: FakeTransport;
  let transport: HostTransport;

  beforeEach(() => {
    device = new FakeTransport();
    host = new FakeTransport();
    transport = new HostTransport(device, host);
  });

  it("is open only while both connections are, and reports the host's details", () => {
    const seen: [ConnectionStatus, string | undefined, boolean][] = [];
    transport.onStatus((status, { info, reconnected }) => seen.push([status, info?.hostname, reconnected]));
    device.become("connecting");
    host.become("connecting");
    host.become("open", { hostname: "server" });
    expect(transport.status()).toBe("connecting");
    device.become("open", { hostname: "laptop" });
    host.become("closed");
    host.become("connecting");
    host.become("open", { hostname: "server" });
    expect(seen).toEqual([
      ["connecting", undefined, false],
      ["open", "server", false],
      ["closed", undefined, false],
      ["connecting", undefined, false],
      ["open", "server", true],
    ]);
  });

  it("passes on the host's request to reload, but not the serving core's", () => {
    device.become("open");
    host.become("open", { hostname: "server" });
    const listener = vi.fn();
    transport.onStatus(listener);
    device.become("open", null, true);
    expect(listener).not.toHaveBeenCalled();
    host.become("open", null, true);
    expect(listener).toHaveBeenCalledWith("open", { info: null, reconnected: true });
  });

  it("keeps this computer's features local and sends the rest to the host", () => {
    const local = ["voice.transcribe", "prefs.set", "remote.status", "hosts.list", "app.notify", "app.setBadge", "app.checkUpdate"] as const;
    const remote = ["threads.list", "threads.send", "projects.list", "agents.list", "app.presence", "storage.status", "fs.list"] as const;
    for (const method of [...local, ...remote]) void transport.request(method, {} as never);
    expect(device.requests.map(([method]) => method)).toEqual(local);
    expect(host.requests.map(([method]) => method)).toEqual(remote);
  });

  it("takes each kind of event from its owner only", () => {
    const seen: string[] = [];
    transport.onEvent((event) => seen.push(event.event));
    for (const event of ["threads.upserted", "hosts.updated", "app.navigate"]) {
      device.emit(event);
      host.emit(event);
    }
    expect(seen).toEqual(["threads.upserted", "hosts.updated", "app.navigate"]);
  });

  it("merges settings and changes each part where it belongs", async () => {
    device.answers = { "settings.get": { voice: "device", idleReleaseMinutes: 1 }, "settings.update": { voice: "changed", idleReleaseMinutes: 1 } };
    host.answers = { "settings.get": { voice: "host", idleReleaseMinutes: 30 } };
    expect(await transport.request("settings.get", {})).toMatchObject({ voice: "device", idleReleaseMinutes: 30 });
    host.answers = {};
    // The host no longer answers; a setting of this computer still changes.
    const updated = await transport.request("settings.update", { patch: { voice: "changed" } as never });
    expect(updated).toMatchObject({ voice: "changed", idleReleaseMinutes: 30 });
    expect(device.requests.at(-1)).toEqual(["settings.update", { patch: { voice: "changed" } }]);
  });
});
