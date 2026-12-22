import { create } from "zustand";
import { connection } from "~/api/client";
import { hostId } from "~/api/hosts";
import { RpcFailure } from "~/api/protocol";
import type { AppInfo, ServerEvent, UpdateCheckResult } from "~/api/types";
import { translate } from "~/i18n";
import { resolvedLanguage, usePrefs } from "./prefs";
import { errorMessage, toast } from "./toast";

/** The core that serves the page, or the other host this window shows. */
export type Machine = "device" | "host";

type Progress = Extract<ServerEvent, { event: "update.progress" }>["data"];

export interface UpdateState {
  check: UpdateCheckResult | null;
  checking: boolean;
  installing: boolean;
  /** Work is still running there; the user decides whether to stop it. */
  confirm: boolean;
  progress: Progress | null;
  /** The machine's own automatic update switch, once read. */
  automatic: boolean | null;
}

const NOTHING: UpdateState = { check: null, checking: false, installing: false, confirm: false, progress: null, automatic: null };

export const useUpdates = create<Record<Machine, UpdateState>>(() => ({ device: NOTHING, host: NOTHING }));

const FIRST_CHECK_MS = 4500;
const CHECK_EVERY_MS = 6 * 3600 * 1000;
const CHECK_AGAIN_MS = 30 * 60 * 1000;

const infos: Record<Machine, AppInfo | null> = { device: null, host: null };
const timers: Partial<Record<Machine, ReturnType<typeof setTimeout>>> = {};
let announced: string | null = null;

const api = (machine: Machine) => connection(machine === "host" ? hostId : null);

function patch(machine: Machine, next: Partial<UpdateState>) {
  useUpdates.setState((state) => ({ [machine]: { ...state[machine], ...next } }) as Partial<Record<Machine, UpdateState>>);
}

/** Whether this page may update that machine and change its switch. */
export function managesUpdates(info: AppInfo | null): boolean {
  return !!info && (!info.remoteClient || info.manageHost);
}

/** A machine answered, the first time or after a restart, which also ends its update. */
export function machineReady(machine: Machine, info: AppInfo) {
  infos[machine] = info;
  const { check } = useUpdates.getState()[machine];
  const outdated = check !== null && check.currentVersion !== info.version;
  patch(machine, { installing: false, progress: null, ...(outdated ? { check: null } : {}) });
  void loadAutomatic(machine);
  // A paired device looks for updates only when asked to.
  const watches = machine === "host" ? info.manageHost : !info.remoteClient;
  if (watches && (check === null || outdated)) schedule(machine, FIRST_CHECK_MS);
}

function schedule(machine: Machine, delay: number) {
  clearTimeout(timers[machine]);
  timers[machine] = setTimeout(() => {
    const check = api(machine).status() === "open" ? checkUpdate(machine, true) : Promise.resolve(null);
    void check.then((result) => {
      if (result) announce(machine, result);
      schedule(machine, result ? CHECK_EVERY_MS : CHECK_AGAIN_MS);
    });
  }, delay);
}

function announce(machine: Machine, { available, latestVersion }: UpdateCheckResult) {
  if (machine !== "device" || !available || !latestVersion || announced === latestVersion) return;
  if (useUpdates.getState().device.automatic && infos.device?.selfUpdate) return;
  announced = latestVersion;
  toast.info(translate(resolvedLanguage(usePrefs.getState().language), "update.availableToast", { version: `v${latestVersion}` }));
}

export function updateProgressed(machine: Machine, progress: Progress) {
  patch(machine, { progress, installing: !progress.done || progress.stage === "restarting" });
  if (progress.error) toast.error(progress.error);
}

export async function checkUpdate(machine: Machine, silent = false): Promise<UpdateCheckResult | null> {
  const state = useUpdates.getState()[machine];
  if (state.checking) return state.check;
  patch(machine, { checking: true });
  try {
    const check = await api(machine).request("app.checkUpdate", {});
    patch(machine, { check, checking: false });
    return check;
  } catch (error) {
    patch(machine, { checking: false });
    if (!silent) toast.error(errorMessage(error));
    return null;
  }
}

export async function installUpdate(machine: Machine, force = false) {
  if (useUpdates.getState()[machine].installing) return;
  patch(machine, { installing: true, progress: null, confirm: false });
  try {
    const { restarting } = await api(machine).request("app.installUpdate", force ? { force } : {});
    if (!restarting) patch(machine, { installing: false });
  } catch (error) {
    patch(machine, { installing: false });
    if (!force && error instanceof RpcFailure && error.code === "background_work") patch(machine, { confirm: true });
    else toast.error(errorMessage(error));
  }
}

export function dismissUpdateConfirm(machine: Machine) {
  patch(machine, { confirm: false });
}

export async function loadAutomatic(machine: Machine) {
  try {
    const settings = await api(machine).request("settings.get", {});
    patch(machine, { automatic: settings.autoUpdate ?? false });
  } catch {
    // Read again when the machine answers next.
  }
}

export async function setAutomatic(machine: Machine, autoUpdate: boolean) {
  try {
    const settings = await api(machine).request("settings.update", { patch: { autoUpdate } });
    patch(machine, { automatic: settings.autoUpdate });
  } catch (error) {
    toast.error(errorMessage(error));
  }
}

/** The machine whose update the sidebar offers: this computer first, then the host it shows. */
export function offeredUpdate(state: Record<Machine, UpdateState>): UpdateState | null {
  const offers = ({ installing, check }: UpdateState) => installing || (!!check?.available && !!check.latestVersion);
  if (offers(state.device)) return state.device;
  return offers(state.host) && (state.host.installing || state.host.check?.canAutoInstall) ? state.host : null;
}
