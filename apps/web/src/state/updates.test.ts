import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RpcFailure } from "~/api/protocol";
import type { AppInfo, UpdateCheckResult } from "~/api/types";

const request = vi.fn();
vi.mock("~/api/client", () => ({ connection: () => ({ request, status: () => "open" }) }));
vi.mock("./prefs", () => ({ usePrefs: { getState: () => ({ language: "en" }) }, resolvedLanguage: () => "en" }));
vi.mock("~/i18n", () => ({ translate: (_: string, key: string) => key }));

const { installUpdate, machineReady, managesUpdates, offeredUpdate, setAutomatic, updateProgressed, useUpdates } = await import("./updates");

const info = (over: Partial<AppInfo> = {}) => ({ version: "1.0.0", remoteClient: false, manageHost: true, selfUpdate: true, ...over }) as AppInfo;
const check: UpdateCheckResult = {
  currentVersion: "1.0.0",
  latestVersion: "1.1.0",
  available: true,
  canAutoInstall: true,
  releaseUrl: null,
  notes: null,
  publishedAt: null,
};
const initial = useUpdates.getState();
const checks = () => request.mock.calls.filter(([method]) => method === "app.checkUpdate").length;

beforeEach(() => {
  vi.useFakeTimers();
  useUpdates.setState(initial, true);
  request.mockReset();
  request.mockImplementation(async (method: string) => (method === "app.checkUpdate" ? check : { autoUpdate: false }));
});
afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("updates", () => {
  it("lets this computer and management pairings update a machine", () => {
    expect(managesUpdates(null)).toBe(false);
    expect(managesUpdates(info())).toBe(true);
    expect(managesUpdates(info({ remoteClient: true, manageHost: true }))).toBe(true);
    expect(managesUpdates(info({ remoteClient: true, manageHost: false }))).toBe(false);
  });

  it("offers this computer's update first and a host's only when it can install it", () => {
    const { device, host } = initial;
    const offer = { ...host, check };
    expect(offeredUpdate({ device, host })).toBeNull();
    expect(offeredUpdate({ device, host: offer })).toBe(offer);
    expect(offeredUpdate({ device, host: { ...host, check: { ...check, canAutoInstall: false } } })).toBeNull();
    const own = { ...device, check: { ...check, canAutoInstall: false } };
    expect(offeredUpdate({ device: own, host: offer })).toBe(own);
  });

  it("keeps checking while the app stays open, but not for a paired device", async () => {
    machineReady("device", info());
    await vi.advanceTimersByTimeAsync(5000);
    expect(checks()).toBe(1);
    machineReady("device", info());
    await vi.advanceTimersByTimeAsync(6 * 3600 * 1000);
    expect(checks()).toBe(2);
    machineReady("host", info({ remoteClient: true, manageHost: false }));
    await vi.advanceTimersByTimeAsync(5000);
    expect(checks()).toBe(2);
  });

  it("finishes when the machine comes back as the new version", async () => {
    machineReady("host", info({ remoteClient: true }));
    await vi.advanceTimersByTimeAsync(5000);
    updateProgressed("host", { stage: "restarting", downloadedBytes: 1, totalBytes: 1, done: true, error: null });
    expect(useUpdates.getState().host.installing).toBe(true);
    machineReady("host", info({ remoteClient: true, version: "1.1.0" }));
    expect(useUpdates.getState().host).toMatchObject({ installing: false, progress: null, check: null });
  });

  it("asks before stopping running work", async () => {
    request.mockRejectedValueOnce(new RpcFailure("background_work", "busy"));
    await installUpdate("host");
    expect(useUpdates.getState().host).toMatchObject({ installing: false, confirm: true });
    request.mockResolvedValueOnce({ restarting: true, openedExternal: false });
    await installUpdate("host", true);
    expect(request).toHaveBeenLastCalledWith("app.installUpdate", { force: true });
    expect(useUpdates.getState().host).toMatchObject({ installing: true, confirm: false });
  });

  it("keeps each machine's switch apart", async () => {
    request.mockResolvedValueOnce({ autoUpdate: true });
    await setAutomatic("host", true);
    expect(useUpdates.getState().host.automatic).toBe(true);
    expect(useUpdates.getState().device.automatic).toBeNull();
  });
});
