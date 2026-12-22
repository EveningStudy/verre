import { connection } from "~/api/client";
import type { PrefsData } from "./prefs";

/** This device's preferences as one core stores them. `prefs.set` replaces all of them, so every
 * writer on this page goes through the same copy. */
class CorePrefs {
  private data: PrefsData | null = null;
  private saving: Promise<unknown> = Promise.resolve();
  private writes = 0;

  constructor(private readonly id: string | null) {}

  /** What the core has now, or null when it has none yet. */
  async load(): Promise<PrefsData | null> {
    const writes = this.writes;
    const { prefs } = await connection(this.id).request("prefs.get", {});
    const stored = prefs && typeof prefs === "object" && !Array.isArray(prefs) ? (prefs as PrefsData) : null;
    if (writes === this.writes) this.data = stored ?? {};
    return stored && Object.keys(stored).length > 0 ? stored : null;
  }

  async save(patch: Partial<PrefsData>) {
    if (!this.data) await this.load();
    this.writes += 1;
    const prefs = { ...this.data, ...patch };
    this.data = prefs;
    const sent = connection(this.id).request("prefs.set", { prefs: prefs as never });
    this.saving = sent.catch(() => undefined);
    await sent;
  }

  settled() {
    return this.saving;
  }
}

const cores = new Map<string | null, CorePrefs>();

export function corePrefs(id: string | null) {
  let found = cores.get(id);
  if (!found) cores.set(id, (found = new CorePrefs(id)));
  return found;
}

export async function corePrefsSettled() {
  await Promise.all([...cores.values()].map((core) => core.settled()));
}

export function forgetCorePrefs(id: string) {
  cores.delete(id);
}
