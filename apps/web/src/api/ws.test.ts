import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RpcFailure } from "./protocol";
import { WsTransport } from "./ws";

class FakeWebSocket {
  static OPEN = 1;
  static CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readyState = 0;
  binaryType: BinaryType = "blob";
  sent: string[] = [];
  closedWith: number | undefined;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; wasClean: boolean }) => void) | null = null;

  constructor(public readonly url: string) {
    FakeWebSocket.instances.push(this);
  }

  send(data: string) {
    this.sent.push(data);
  }

  close(code?: number) {
    this.closedWith = code;
    this.readyState = FakeWebSocket.CLOSED;
  }

  open() {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.();
  }

  receive(data: unknown) {
    this.onmessage?.({ data });
  }

  drop(code = 1006, wasClean = false) {
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code, wasClean });
  }
}

async function gzipArrayBuffer(text: string): Promise<ArrayBuffer> {
  const bytes = new TextEncoder().encode(text);
  const stream = new CompressionStream("gzip");
  const writer = stream.writable.getWriter();
  const write = writer.write(bytes).then(() => writer.close());
  const [buffer] = await Promise.all([new Response(stream.readable).arrayBuffer(), write]);
  return buffer;
}

describe("WsTransport", () => {
  const originalWebSocket = globalThis.WebSocket;
  const originalWindow = globalThis.window;
  const originalDocument = globalThis.document;

  beforeEach(() => {
    FakeWebSocket.instances = [];
    vi.spyOn(Math, "random").mockReturnValue(0.5);
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("window", { addEventListener: vi.fn() });
    vi.stubGlobal("document", { addEventListener: vi.fn(), visibilityState: "visible" });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.stubGlobal("WebSocket", originalWebSocket);
    vi.stubGlobal("window", originalWindow);
    vi.stubGlobal("document", originalDocument);
  });

  function createTransport() {
    const transport = new WsTransport("ws://127.0.0.1:47600/api/ws", () => ({
      clientName: "test",
      protocolVersion: 1,
      session: "sess-1",
    }));
    transport.start();
    return transport;
  }

  function completeHello(socket: FakeWebSocket) {
    socket.open();
    const hello = JSON.parse(socket.sent[0]!) as { id: number; method: string; params: Record<string, unknown> };
    expect(hello.method).toBe("app.hello");
    socket.receive(JSON.stringify({ id: hello.id, result: { version: "0.7.3", protocolVersion: 1 } }));
    return hello;
  }

  it("negotiates gzip compression and preserves frame order across compressed and plain frames", async () => {
    const transport = createTransport();
    const events: string[] = [];
    transport.onEvent((event) => events.push(`event:${event.event}`));

    const socket = FakeWebSocket.instances[0]!;
    expect(socket.binaryType).toBe("arraybuffer");
    const hello = completeHello(socket);
    expect(hello.params.compression).toEqual(["gzip"]);

    const pending = transport.request("projects.list", {}).then((result) => {
      events.push(`response:${result.projects.length}`);
      return result;
    });
    const req = JSON.parse(socket.sent[1]!) as { id: number };

    // Deliver a gzipped response followed immediately by a plain text event.
    const compressed = await gzipArrayBuffer(JSON.stringify({ id: req.id, result: { projects: [] } }));
    socket.receive(compressed);
    socket.receive(JSON.stringify({ event: "projects.updated", data: { projects: [] } }));

    const result = await pending;
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(result).toEqual({ projects: [] });
    expect(events).toEqual(["response:0", "event:projects.updated"]);
  });

  it("keeps the socket open when an event listener throws on a compressed frame", async () => {
    const transport = createTransport();
    const seen: string[] = [];
    transport.onEvent((event) => {
      if (event.event === "projects.updated") throw new Error("listener bug");
      seen.push(event.event);
    });
    const socket = FakeWebSocket.instances[0]!;
    completeHello(socket);

    const brokenEvent = await gzipArrayBuffer(JSON.stringify({ event: "projects.updated", data: { projects: [] } }));
    const nextEvent = JSON.stringify({ event: "agents.updated", data: { agents: [] } });
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    socket.receive(brokenEvent);
    socket.receive(nextEvent);
    await new Promise((resolve) => setTimeout(resolve, 20));

    expect(transport.status()).toBe("open");
    expect(seen).toEqual(["agents.updated"]);
    expect(errorSpy).toHaveBeenCalledTimes(1);
  });

  it("keeps exponential backoff when connections drop shortly after hello and resets once stable", () => {
    vi.useFakeTimers();
    createTransport();

    // First socket opens, completes hello, then drops after 2 seconds (unstable).
    const first = FakeWebSocket.instances[0]!;
    completeHello(first);
    vi.advanceTimersByTime(2_000);
    first.drop();

    // Backoff with random=0.5 is exact base delay: 500ms -> 1000ms -> 2000ms.
    vi.advanceTimersByTime(499);
    expect(FakeWebSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(FakeWebSocket.instances).toHaveLength(2);

    const second = FakeWebSocket.instances[1]!;
    completeHello(second);
    vi.advanceTimersByTime(2_000);
    second.drop();

    vi.advanceTimersByTime(999);
    expect(FakeWebSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(FakeWebSocket.instances).toHaveLength(3);

    // Third socket stays open for 15s (stable) before dropping -> backoff resets to 500ms.
    const third = FakeWebSocket.instances[2]!;
    completeHello(third);
    vi.advanceTimersByTime(15_000);
    third.drop();

    vi.advanceTimersByTime(499);
    expect(FakeWebSocket.instances).toHaveLength(3);
    vi.advanceTimersByTime(1);
    expect(FakeWebSocket.instances).toHaveLength(4);
  });

  it("extends heartbeat on server activity and closes with 4000 only after 8s silence", () => {
    vi.useFakeTimers();
    const transport = createTransport();
    const socket = FakeWebSocket.instances[0]!;
    completeHello(socket);

    // Activity at 20s defers the 25s idle ping to 45s.
    vi.advanceTimersByTime(20_000);
    socket.receive(JSON.stringify({ event: "projects.updated", data: { projects: [] } }));
    vi.advanceTimersByTime(24_999);
    expect(socket.sent).toHaveLength(1);

    // At 25s after last activity, app.ping goes out.
    vi.advanceTimersByTime(1);
    expect(socket.sent).toHaveLength(2);
    expect(JSON.parse(socket.sent[1]!).method).toBe("app.ping");

    // Still alive at 7.9s; closes with 4000 at 8s.
    vi.advanceTimersByTime(7_999);
    expect(transport.status()).toBe("open");
    vi.advanceTimersByTime(1);
    expect(transport.status()).toBe("closed");
    expect(socket.closedWith).toBe(4000);
  });

  it("probes immediately on online event even right after recent server activity", () => {
    vi.useFakeTimers();
    const listeners = new Map<string, () => void>();
    vi.stubGlobal("window", {
      addEventListener: (event: string, fn: () => void) => {
        listeners.set(event, fn);
      },
    });
    createTransport();
    const socket = FakeWebSocket.instances[0]!;
    completeHello(socket);

    socket.receive(JSON.stringify({ event: "projects.updated", data: { projects: [] } }));
    listeners.get("online")?.();
    expect(socket.sent).toHaveLength(2);
    expect(JSON.parse(socket.sent[1]!).method).toBe("app.ping");
  });

  it("notifies open status before flushing queued requests and sets closed before rejecting in-flight calls", async () => {
    vi.useFakeTimers();
    const transport = createTransport();
    const order: string[] = [];

    const queued = transport.request("threads.open", { threadId: "t1", limit: 200 });
    transport.onStatus((status) => {
      if (status === "open") {
        void transport.request("projects.list", {}).catch(() => undefined);
      }
    });

    const socket = FakeWebSocket.instances[0]!;
    completeHello(socket);

    const methods = socket.sent.slice(1).map((frame) => (JSON.parse(frame) as { method: string }).method);
    expect(methods).toEqual(["projects.list", "threads.open"]);

    const rejection = queued.catch((error: unknown) => {
      order.push(`status:${transport.status()}`);
      expect(error).toBeInstanceOf(RpcFailure);
      expect((error as RpcFailure).code).toBe("disconnected");
    });
    socket.drop();
    await rejection;
    expect(order).toEqual(["status:closed"]);
  });
});
