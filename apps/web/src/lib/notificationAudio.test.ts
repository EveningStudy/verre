import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

class Audio {
  state = "running";
  currentTime = 1;
  sampleRate = 48000;
  stalled = false;
  starts: number[][] = [];
  resume = vi.fn(async () => { this.state = "running"; });
  close = vi.fn(async () => { this.state = "closed"; });
  createBuffer = () => ({});
  createBufferSource() {
    const source = {
      onended: null as (() => void) | null,
      connect() {},
      disconnect() {},
      start: () => queueMicrotask(() => {
        if (this.stalled || this.state !== "running") return;
        this.currentTime += 0.01;
        source.onended?.();
      }),
    };
    return source;
  }
  createOscillator() {
    const frequency = { value: 0 };
    return { frequency, connect() {}, start: (at: number) => this.starts.push([frequency.value, at]), stop() {} };
  }
  createGain() {
    return { connect() {}, gain: { setValueAtTime() {}, linearRampToValueAtTime() {}, exponentialRampToValueAtTime() {} } };
  }
}

describe("notification audio", () => {
  let first: Audio, next: Audio;
  let chime: typeof import("./notifications");
  beforeEach(async () => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    first = new Audio();
    next = new Audio();
    const contexts = [first, next];
    vi.stubGlobal("window", { AudioContext: class {
      constructor() { return contexts.shift() ?? new Audio(); }
    } });
    chime = await import("./notifications");
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it.each(["running", "suspended", "interrupted"])("plays just the original two taps from %s", async (state) => {
    first.state = state;
    await chime.playNotificationChime("complete");
    expect(first.starts.map(([hz]) => hz)).toEqual([830.61, 1108.73].flatMap((hz) => [hz, hz * 2.32, hz * 4.25]));
    expect(first.starts[3]![1]! - first.starts[0]![1]!).toBeCloseTo(0.11);
    expect(first.resume).toHaveBeenCalledTimes(state === "running" ? 0 : 1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it.each([
    ["glass", 3, [830.61, 1108.73], [1108.73, 1108.73], [554.37, 415.3]],
    ["classic", 1, [523.25, 659.25], [587.33, 783.99], [392, 311.13]],
    ["marimba", 3, [440, 587.33, 739.99], [739.99, 739.99], [369.99, 293.66]],
  ] as const)("plays the notes of %s for each event", async (sound, partials, complete, input, error) => {
    for (const [kind, notes] of Object.entries({ complete, input, error })) {
      first.starts = [];
      expect(await chime.playNotificationChime(kind as "complete" | "input" | "error", sound)).toBe("scheduled");
      expect(first.starts.filter((_, index) => index % partials === 0).map(([hz]) => hz)).toEqual(notes);
      expect(first.starts).toHaveLength(notes.length * partials);
    }
  });

  it("replaces a closed context cached on the first gesture", async () => {
    chime.unlockNotificationAudio();
    await first.close();
    await chime.playNotificationChime("input");
    expect(next.starts).toHaveLength(6);
    expect(next.starts[0]![0]).toBe(1108.73);
    expect(next.starts[3]![0]).toBe(1108.73);
  });

  it.each(["reject", "throw", "still interrupted"])("recovers once if resume fails to run (%s)", async (fault) => {
    first.state = "interrupted";
    first.resume.mockImplementation(() => {
      if (fault === "throw") throw new Error("resume");
      if (fault === "reject") return Promise.reject(new Error("resume"));
      return Promise.resolve();
    });
    await chime.playNotificationChime("error");
    expect(first.starts).toEqual([]);
    expect(first.close).toHaveBeenCalledOnce();
    expect(next.starts).toHaveLength(6);
    expect(next.starts[0]![0]).toBe(554.37);
    expect(next.starts[3]![0]).toBe(415.3);
    expect(console.warn).toHaveBeenCalledOnce();
  });

  it("shares a stalled clock recovery across kinds without duplicating a chime", async () => {
    first.stalled = true;
    const alerts = ["complete", "input", "input"] as const;
    const playing = alerts.map((kind) => chime.playNotificationChime(kind));
    await vi.advanceTimersByTimeAsync(499);
    expect(first.starts).toEqual([]);
    expect(first.close).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(await Promise.all(playing)).toEqual(["scheduled", "scheduled", "skipped"]);
    expect(first.close).toHaveBeenCalledOnce();
    expect(next.starts).toHaveLength(12);
  });

  it("leaves the chime to a device that is slow to wake, but not forever", async () => {
    first.stalled = next.stalled = true;
    const result = chime.playNotificationChime("complete");
    await vi.advanceTimersByTimeAsync(900);
    expect(await result).toBe("scheduled");
    expect(first.starts).toEqual([]);
    expect(next.starts).toHaveLength(6);
    await vi.advanceTimersByTimeAsync(2999);
    expect(next.close).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(next.close).toHaveBeenCalledOnce();
  });

  it("keeps a context whose device woke up", async () => {
    first.stalled = next.stalled = true;
    const result = chime.playNotificationChime("complete");
    await vi.advanceTimersByTimeAsync(900);
    expect(await result).toBe("scheduled");
    next.currentTime += 1;
    await vi.advanceTimersByTimeAsync(3000);
    expect(next.close).not.toHaveBeenCalled();
  });

  it("bounds two pending resumes and never plays when they resolve late", async () => {
    const releases: (() => void)[] = [];
    for (const ctx of [first, next]) {
      ctx.state = "suspended";
      ctx.resume.mockImplementation(() => new Promise<void>((resolve) => releases.push(() => {
        ctx.state = "running";
        resolve();
      })));
    }
    const result = chime.playNotificationChime("complete");
    await vi.advanceTimersByTimeAsync(999);
    vi.setSystemTime(Date.now() + 5);
    await vi.advanceTimersByTimeAsync(1);
    expect(releases).toHaveLength(2);
    expect(await result).toBe("failed");
    releases.forEach((resume) => resume());
    await vi.runAllTimersAsync();
    expect([...first.starts, ...next.starts]).toEqual([]);
    expect(console.warn).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("drops an old alert when the page wakes after its deadline", async () => {
    const result = chime.playNotificationChime("input");
    vi.setSystemTime(Date.now() + 1001);
    expect(await result).toBe("skipped");
    expect(first.starts).toEqual([]);
  });

  it("keeps only the newer same-kind alert while recovery is in progress", async () => {
    first.stalled = true;
    const older = chime.playNotificationChime("input");
    await vi.advanceTimersByTimeAsync(400);
    const newer = chime.playNotificationChime("input");
    await vi.advanceTimersByTimeAsync(100);
    expect(await older).toBe("skipped");
    expect(await newer).toBe("scheduled");
    expect(next.starts).toHaveLength(6);
  });

  it("checks the state again when rendering completes", async () => {
    const result = chime.playNotificationChime("input");
    queueMicrotask(() => { first.state = "interrupted"; });
    expect(await result).toBe("scheduled");
    expect(first.starts).toEqual([]);
    expect(next.starts).toHaveLength(6);
  });

  it("allows a later gesture to resume a pending context", async () => {
    first.state = "suspended";
    let release!: () => void;
    first.resume.mockImplementationOnce(() => new Promise<void>((resolve) => { release = resolve; }));
    const result = chime.playNotificationChime("error");
    chime.unlockNotificationAudio();
    release();
    expect(await result).toBe("scheduled");
    expect(first.starts).toHaveLength(6);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("preserves the 400 ms per-kind debounce", async () => {
    await chime.playNotificationChime("input");
    await vi.advanceTimersByTimeAsync(399);
    expect(await chime.playNotificationChime("input")).toBe("skipped");
    await vi.advanceTimersByTimeAsync(1);
    expect(await chime.playNotificationChime("input")).toBe("scheduled");
    expect(first.starts).toHaveLength(12);
  });

  it("does not replay a partially scheduled chime", async () => {
    vi.spyOn(first, "createGain").mockReturnValueOnce(first.createGain()).mockImplementation(() => { throw new Error("gain"); });
    expect(await chime.playNotificationChime("complete")).toBe("failed");
    expect(first.starts).toHaveLength(1);
    expect(next.starts).toEqual([]);
    expect(console.warn).toHaveBeenCalledOnce();
    expect(await chime.playNotificationChime("input")).toBe("scheduled");
    expect(next.starts).toHaveLength(6);
  });

  it.each(["reject", "throw"])("recovers even when disposing of the failed context fails (%s)", async (fault) => {
    first.close.mockImplementation(() => {
      if (fault === "throw") throw new Error("close");
      return Promise.reject(new Error("close"));
    });
    vi.spyOn(first, "createBufferSource").mockImplementation(() => { throw new Error("source"); });
    expect(await chime.playNotificationChime("error")).toBe("scheduled");
    expect(first.starts).toEqual([]);
    expect(next.starts).toHaveLength(6);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("does not rebuild after waking past the alert lifetime", async () => {
    first.stalled = true;
    const result = chime.playNotificationChime("complete");
    vi.setSystemTime(Date.now() + 501);
    await vi.advanceTimersByTimeAsync(500);
    expect(await result).toBe("failed");
    expect(next.currentTime).toBe(1);
    expect(next.starts).toEqual([]);
  });

  it("handles a rejected unlock and reports a failed constructor", async () => {
    first.state = "suspended";
    first.resume.mockRejectedValueOnce(new Error("blocked"));
    chime.unlockNotificationAudio();
    await vi.advanceTimersByTimeAsync(0);
    expect(console.warn).toHaveBeenCalledOnce();
    expect(await chime.playNotificationChime("input")).toBe("scheduled");
    await first.close();
    vi.stubGlobal("window", { AudioContext: class { constructor() { throw new Error("limit"); } } });
    expect(await chime.playNotificationChime("error")).toBe("failed");
    expect(console.warn).toHaveBeenCalledTimes(2);
  });

  it("reports unavailable audio without repeated warnings", async () => {
    vi.stubGlobal("window", {});
    expect(await chime.playNotificationChime("error")).toBe("failed");
    expect(await chime.playNotificationChime("input")).toBe("failed");
    expect(console.warn).toHaveBeenCalledOnce();
  });
});
