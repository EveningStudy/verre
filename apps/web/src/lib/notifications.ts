import type { NotificationMode, NotificationSettings, Settings, ThreadSummary } from "~/api/types";

export const DEFAULT_NOTIFICATION_SETTINGS: NotificationSettings = {
  mode: "notifications",
  onComplete: true,
  onInput: true,
  onError: true,
  backgroundOnly: true,
  badgeEnabled: true,
  badgeScope: "attention",
  badgeClear: "on_thread_open",
};

export function resolvedNotificationSettings(settings: Settings | null | undefined): NotificationSettings {
  const base = settings?.notifications;
  const mode: NotificationMode = settings?.notificationsEnabled === false && !base ? "off" : (base?.mode ?? "notifications");
  return { ...DEFAULT_NOTIFICATION_SETTINGS, ...base, mode };
}

export function hasPopup(mode: NotificationMode): boolean {
  return mode === "notifications" || mode === "notifications_and_sound";
}

export function hasSound(mode: NotificationMode): boolean {
  return mode === "sound" || mode === "notifications_and_sound";
}

export type NotificationKind = "complete" | "input" | "error";

/** Two taps on a glass: rising when done, level when waiting for you, falling and lower on failure. */
const CHIME_TAPS: Record<NotificationKind, readonly [number, number]> = {
  complete: [830.61, 1108.73],
  input: [1108.73, 1108.73],
  error: [554.37, 415.3],
};

/** Vibration modes of a wine glass, as [frequency ratio, level, seconds to fade by 80 dB]. */
const GLASS_MODES = [
  [1, 0.24, 1.1],
  [2.32, 0.05, 0.5],
  [4.25, 0.018, 0.2],
] as const;

const TAP_GAP = 0.11;

let audioCtx: AudioContext | null = null;
const lastPlayedAt: Partial<Record<NotificationKind, number>> = {};

function getAudioContext(): AudioContext | null {
  if (typeof window === "undefined") return null;
  const Ctor = window.AudioContext;
  if (!Ctor) return null;
  if (!audioCtx) {
    try {
      audioCtx = new Ctor();
    } catch {
      return null;
    }
  }
  return audioCtx;
}

export function unlockNotificationAudio(): void {
  const ctx = getAudioContext();
  if (!ctx) return;
  try {
    if (ctx.state === "suspended") void ctx.resume().catch(() => undefined);
  } catch {
    // Ignore restricted autoplay environments.
  }
}

export async function playNotificationChime(kind: NotificationKind): Promise<void> {
  const ctx = getAudioContext();
  if (!ctx) return;
  const nowMs = Date.now();
  if (nowMs - (lastPlayedAt[kind] ?? 0) < 400) return;
  lastPlayedAt[kind] = nowMs;
  try {
    if (ctx.state === "suspended") await ctx.resume();
    // Without a click on the page yet, resuming waits for one; by then the alert is stale.
    if (ctx.state !== "running" || Date.now() - nowMs > 1000) return;
    const start = ctx.currentTime + 0.01;
    for (const [index, freq] of CHIME_TAPS[kind].entries()) {
      const t0 = start + index * TAP_GAP;
      for (const [ratio, level, fade] of GLASS_MODES) {
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        osc.frequency.value = freq * ratio;
        gain.gain.setValueAtTime(0, t0);
        gain.gain.linearRampToValueAtTime(level, t0 + 0.003);
        gain.gain.exponentialRampToValueAtTime(level / 10_000, t0 + fade);
        osc.connect(gain);
        gain.connect(ctx.destination);
        osc.start(t0);
        osc.stop(t0 + fade);
      }
    }
  } catch {
    // Audio playback is best-effort.
  }
}

export function computeBadgeCount(
  threads: Record<string, ThreadSummary>,
  unreadCompleted: Record<string, boolean>,
  settings: NotificationSettings,
): number {
  if (!settings.badgeEnabled) return 0;
  const counted = new Set<string>();
  for (const thread of Object.values(threads)) {
    if (thread.parent) continue;
    if (thread.status === "awaiting_input") counted.add(thread.id);
    else if (settings.badgeScope === "attention" && !thread.archived && unreadCompleted[thread.id]) counted.add(thread.id);
  }
  return counted.size;
}

let originalFavicon: HTMLLinkElement | undefined;
let badgeFavicon: HTMLLinkElement | undefined;

export function setBrowserBadge(count: number): void {
  if (typeof document === "undefined") return;
  if (count <= 0) {
    if (badgeFavicon) {
      badgeFavicon.remove();
      badgeFavicon = undefined;
      if (originalFavicon) document.head.append(originalFavicon);
      originalFavicon = undefined;
    }
    return;
  }
  try {
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 64;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.fillStyle = "#e5484d";
    ctx.beginPath();
    ctx.arc(32, 32, 28, 0, Math.PI * 2);
    ctx.fill();
    ctx.fillStyle = "#ffffff";
    ctx.font = `600 ${count > 9 ? 30 : 40}px "Segoe UI", sans-serif`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(count > 9 ? "9+" : String(count), 32, 34);
    if (!badgeFavicon) {
      originalFavicon = document.querySelector<HTMLLinkElement>('link[rel="icon"]') ?? undefined;
      badgeFavicon = document.createElement("link");
      badgeFavicon.rel = "icon";
      badgeFavicon.type = "image/png";
      badgeFavicon.sizes.value = "64x64";
      originalFavicon?.remove();
      document.head.append(badgeFavicon);
    }
    badgeFavicon.href = canvas.toDataURL("image/png");
  } catch {
    // Ignore headless/restricted canvas environments.
  }
}
