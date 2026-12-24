import type { BadgeParams, BadgeTone, NotificationMode, NotificationSettings, NotificationSound, Settings, ThreadSummary } from "~/api/types";
import { threadAttention } from "~/state/threadState";

export const DEFAULT_NOTIFICATION_SETTINGS: NotificationSettings = {
  mode: "notifications",
  sound: "glass",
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

interface Chime {
  taps: Record<NotificationKind, readonly number[]>;
  /** Seconds between taps. */
  gap: number;
  /** Seconds for a tap to reach full level. */
  attack: number;
  /** What rings in one tap, as [frequency ratio, level, seconds to fade by 80 dB]. */
  modes: readonly (readonly [number, number, number])[];
}

/** In each one, done rises and failure falls to lower notes. Levels are set so that all three sound about as loud. */
const CHIMES: Record<NotificationSound, Chime> = {
  glass: {
    taps: { complete: [830.61, 1108.73], input: [1108.73, 1108.73], error: [554.37, 415.3] },
    gap: 0.11,
    attack: 0.003,
    modes: [[1, 0.24, 1.1], [2.32, 0.05, 0.5], [4.25, 0.018, 0.2]],
  },
  classic: {
    taps: { complete: [523.25, 659.25], input: [587.33, 783.99], error: [392, 311.13] },
    gap: 0.095,
    attack: 0.008,
    modes: [[1, 0.3, 0.265]],
  },
  marimba: {
    taps: { complete: [440, 587.33, 739.99], input: [739.99, 739.99], error: [369.99, 293.66] },
    gap: 0.1,
    attack: 0.002,
    modes: [[1, 0.38, 0.5], [3.93, 0.06, 0.14], [9.24, 0.016, 0.05]],
  },
};

export const NOTIFICATION_SOUNDS = Object.keys(CHIMES) as NotificationSound[];

const CHIME_LIFETIME_MS = 1000;
/** Time for a fresh start of each audio context tried. */
const START_BUDGETS_MS = [500, 400];
/** How long a sleeping output device, such as a Bluetooth headset, may hold a chime back. */
const DEVICE_WAKE_MS = 3000;
const lastRequestedAt: Partial<Record<NotificationKind, number>> = {};
let audioCtx: AudioContext | undefined;
let preparing: Promise<AudioContext | undefined> | undefined;
let warned = false;

function warnAudio(error: unknown) {
  if (!warned) console.warn("Verre notification audio", audioCtx?.state, error);
  warned = true;
}

async function discardAudio(ctx: AudioContext) {
  if (ctx === audioCtx) audioCtx = undefined;
  if (ctx.state !== "closed") await ctx.close();
}

function getAudioContext() {
  if (typeof window === "undefined" || !window.AudioContext) throw new Error("Web Audio unavailable");
  if (!audioCtx || audioCtx.state === "closed") audioCtx = new window.AudioContext();
  return audioCtx;
}

export function unlockNotificationAudio(): void {
  try {
    const ctx = getAudioContext();
    if (ctx.state !== "running") void ctx.resume().catch(warnAudio);
  } catch (error) {
    warnAudio(error);
  }
}

async function checkRendering(ctx: AudioContext, budget: number) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error("Audio start timed out")), budget);
  });
  try {
    if (ctx.state !== "running") await Promise.race([ctx.resume(), timeout]);
    if (ctx.state !== "running") throw new Error("Audio did not resume");
    // A running context can stall. Wait for one silent sample before queuing audible nodes.
    const source = ctx.createBufferSource();
    source.buffer = ctx.createBuffer(1, 1, ctx.sampleRate);
    source.connect(ctx.destination);
    try {
      const rendered = new Promise<void>((resolve) => { source.onended = () => resolve(); });
      source.start();
      await Promise.race([rendered, timeout]);
    } finally {
      source.onended = null;
      source.disconnect();
    }
  } finally {
    clearTimeout(timer);
  }
}

/** Drops a chime its device has not begun to play, so that it cannot sound much later. */
function dropUnlessPlaying(ctx: AudioContext) {
  const stoppedAt = ctx.currentTime;
  setTimeout(() => {
    if (ctx.currentTime === stoppedAt) void discardAudio(ctx).catch(warnAudio);
  }, DEVICE_WAKE_MS);
}

async function prepareAudio(requestedAt: number) {
  for (const [attempt, budget] of START_BUDGETS_MS.entries()) {
    const remaining = requestedAt + CHIME_LIFETIME_MS - Date.now();
    if (remaining <= 0) break;
    const ctx = getAudioContext();
    try {
      await checkRendering(ctx, Math.min(remaining, budget));
      if (ctx.state !== "running") throw new Error("Audio interrupted during startup");
      return ctx;
    } catch (error) {
      warnAudio(error);
      if (attempt === START_BUDGETS_MS.length - 1 && ctx.state === "running") {
        dropUnlessPlaying(ctx);
        return ctx;
      }
      void discardAudio(ctx).catch(warnAudio);
    }
  }
}

export async function playNotificationChime(
  kind: NotificationKind,
  sound: NotificationSound = DEFAULT_NOTIFICATION_SETTINGS.sound,
): Promise<"scheduled" | "skipped" | "failed"> {
  const nowMs = Date.now();
  if (nowMs - (lastRequestedAt[kind] ?? -Infinity) < 400) return "skipped";
  lastRequestedAt[kind] = nowMs;
  let ctx: AudioContext | undefined;
  try {
    preparing ??= prepareAudio(nowMs).finally(() => { preparing = undefined; });
    ctx = await preparing;
    if (lastRequestedAt[kind] !== nowMs) return "skipped";
    if (!ctx) return "failed";
    if (Date.now() - nowMs > CHIME_LIFETIME_MS) return "skipped";
    if (ctx !== audioCtx || ctx.state !== "running") throw new Error("Audio unavailable before scheduling");
    const start = ctx.currentTime + 0.01;
    const { taps, gap, attack, modes } = CHIMES[sound];
    for (const [index, freq] of taps[kind].entries()) {
      const t0 = start + index * gap;
      for (const [ratio, level, fade] of modes) {
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        osc.frequency.value = freq * ratio;
        gain.gain.setValueAtTime(0, t0);
        gain.gain.linearRampToValueAtTime(level, t0 + attack);
        gain.gain.exponentialRampToValueAtTime(level / 10_000, t0 + fade);
        osc.connect(gain);
        gain.connect(ctx.destination);
        osc.start(t0);
        osc.stop(t0 + fade);
      }
    }
    warned = false;
    return "scheduled";
  } catch (error) {
    warnAudio(error);
    if (ctx && ctx === audioCtx) void discardAudio(ctx).catch(warnAudio);
    return "failed";
  }
}

export function computeBadgeState(
  threads: Record<string, ThreadSummary>,
  unreadCompleted: Record<string, boolean>,
  settings: NotificationSettings,
): BadgeParams {
  if (!settings.badgeEnabled) return { count: 0, tone: "attention" };
  const counted = new Set<string>();
  let hasInput = false;
  for (const thread of Object.values(threads)) {
    if (thread.parent) continue;
    if (threadAttention(thread) === "input") {
      counted.add(thread.id);
      hasInput = true;
    } else if (settings.badgeScope === "attention" && !thread.archived && unreadCompleted[thread.id]) {
      counted.add(thread.id);
    }
  }
  return { count: counted.size, tone: hasInput ? "input" : "attention" };
}

/** Adds what waits on machines the window does not show. `unread` is false once focus cleared it. */
export function addBadge(
  own: BadgeParams,
  others: readonly { awaiting: number; unread: number }[],
  unread: boolean,
  settings: NotificationSettings,
): BadgeParams {
  if (!settings.badgeEnabled) return own;
  const awaiting = others.reduce((sum, host) => sum + host.awaiting, 0);
  const finished = unread && settings.badgeScope === "attention" ? others.reduce((sum, host) => sum + host.unread, 0) : 0;
  return { count: own.count + awaiting + finished, tone: awaiting > 0 ? "input" : own.tone };
}

let originalFavicon: HTMLLinkElement | undefined;
let badgeFavicon: HTMLLinkElement | undefined;
let baseFaviconImage: HTMLImageElement | undefined;
let activeBrowserBadge: BadgeParams | null = null;

function ensureBaseFaviconImage(href: string): HTMLImageElement | undefined {
  if (typeof Image === "undefined" || !href) return undefined;
  if (baseFaviconImage && baseFaviconImage.dataset.src === href) {
    return baseFaviconImage;
  }
  const img = new Image();
  img.dataset.src = href;
  img.onload = () => {
    if (activeBrowserBadge && activeBrowserBadge.count > 0) {
      setBrowserBadge(activeBrowserBadge.count, activeBrowserBadge.tone);
    }
  };
  img.src = href;
  baseFaviconImage = img;
  return img;
}

function drawRoundedRectPath(ctx: CanvasRenderingContext2D, x: number, y: number, w: number, h: number, r: number): void {
  const radius = Math.min(r, w / 2, h / 2);
  ctx.beginPath();
  ctx.moveTo(x + radius, y);
  ctx.arcTo(x + w, y, x + w, y + h, radius);
  ctx.arcTo(x + w, y + h, x, y + h, radius);
  ctx.arcTo(x, y + h, x, y, radius);
  ctx.arcTo(x, y, x + w, y, radius);
  ctx.closePath();
}

function drawVerreBaseFaviconFallback(ctx: CanvasRenderingContext2D): void {
  ctx.save();
  drawRoundedRectPath(ctx, 1, 1, 62, 62, 15);
  ctx.clip();

  const bg = ctx.createLinearGradient(10, 1, 54, 63);
  bg.addColorStop(0, "#c4f0fa");
  bg.addColorStop(0.5, "#9ad6ee");
  bg.addColorStop(1, "#82b6e2");
  ctx.fillStyle = bg;
  ctx.fillRect(1, 1, 62, 62);

  const ink = ctx.createRadialGradient(22, 31, 2, 27, 36, 15);
  ink.addColorStop(0, "#0d2340");
  ink.addColorStop(1, "#061325");
  ctx.fillStyle = ink;
  ctx.beginPath();
  ctx.arc(27.2, 35.6, 12.8, 0, Math.PI * 2);
  ctx.fill();

  const lens = ctx.createLinearGradient(26, 36, 48, 19);
  lens.addColorStop(0, "rgba(72, 136, 194, 0.72)");
  lens.addColorStop(1, "rgba(25, 70, 122, 0.74)");
  ctx.fillStyle = lens;
  ctx.beginPath();
  ctx.arc(36.8, 28.2, 12.3, 0, Math.PI * 2);
  ctx.fill();

  ctx.strokeStyle = "rgba(247, 253, 255, 0.35)";
  ctx.lineWidth = 1.1;
  ctx.stroke();
  ctx.restore();

  drawRoundedRectPath(ctx, 1.5, 1.5, 61, 61, 14.5);
  ctx.strokeStyle = "rgba(255, 255, 255, 0.55)";
  ctx.lineWidth = 1;
  ctx.stroke();
}

export function setBrowserBadge(count: number, tone: BadgeTone = "attention"): void {
  if (typeof document === "undefined") return;
  if (count <= 0) {
    activeBrowserBadge = null;
    if (badgeFavicon) {
      badgeFavicon.remove();
      badgeFavicon = undefined;
      if (originalFavicon) document.head.append(originalFavicon);
      originalFavicon = undefined;
    }
    return;
  }
  activeBrowserBadge = { count, tone };
  try {
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 64;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const existing = originalFavicon ?? document.querySelector<HTMLLinkElement>('link[rel="icon"]') ?? undefined;
    const baseImg = ensureBaseFaviconImage(existing?.href || "/favicon.svg");
    if (baseImg && baseImg.complete && baseImg.naturalWidth > 0) {
      ctx.drawImage(baseImg, 0, 0, 64, 64);
    } else {
      drawVerreBaseFaviconFallback(ctx);
    }

    const overflow = count > 9;
    const label = overflow ? "9+" : String(count);
    const w = overflow ? 32 : 26;
    const h = 26;
    const x = 64 - w - 1;
    const y = 1;
    const r = 8.5;

    ctx.save();
    ctx.shadowColor = tone === "input" ? "rgba(18, 10, 2, 0.55)" : "rgba(4, 12, 24, 0.55)";
    ctx.shadowBlur = 3.5;
    ctx.shadowOffsetY = 1.2;
    drawRoundedRectPath(ctx, x, y, w, h, r);
    const fill = ctx.createLinearGradient(x, y, x, y + h);
    if (tone === "input") {
      fill.addColorStop(0, "#442e12");
      fill.addColorStop(1, "#1d1207");
    } else {
      fill.addColorStop(0, "#16385e");
      fill.addColorStop(1, "#081629");
    }
    ctx.fillStyle = fill;
    ctx.fill();
    ctx.restore();

    drawRoundedRectPath(ctx, x + 1.1, y + 1.1, w - 2.2, h - 2.2, r - 0.9);
    const rim = ctx.createLinearGradient(x, y, x, y + h);
    if (tone === "input") {
      rim.addColorStop(0, "#fce09c");
      rim.addColorStop(1, "#e09132");
    } else {
      rim.addColorStop(0, "#a2e4fc");
      rim.addColorStop(1, "#4da9e0");
    }
    ctx.strokeStyle = rim;
    ctx.lineWidth = 2.1;
    ctx.stroke();

    ctx.fillStyle = tone === "input" ? "#fffbf2" : "#f4fbff";
    ctx.font = `700 ${overflow ? 16.5 : 18.5}px "Segoe UI", -apple-system, BlinkMacSystemFont, sans-serif`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillText(label, x + w / 2, y + h / 2 + 0.8);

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
