import type { TokenUsage } from "~/api/types";
import type { Translate } from "~/i18n";

function activeLocale(locale?: string): string | undefined {
  if (locale) return locale;
  if (typeof document !== "undefined" && document.documentElement.lang) {
    return document.documentElement.lang;
  }
  return undefined;
}

export function relativeTime(ts: number | null | undefined, t: Translate, now = Date.now(), locale?: string) {
  if (!ts) return "";
  const seconds = Math.max(0, Math.round((now - ts) / 1000));
  if (seconds < 45) return t("time.now");
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return t("time.minutes", { n: minutes });
  const hours = Math.round(minutes / 60);
  if (hours < 24) return t("time.hours", { n: hours });
  const days = Math.round(hours / 24);
  if (days < 7) return t("time.days", { n: days });
  const weeks = Math.round(days / 7);
  if (days < 30) return t("time.weeks", { n: weeks });
  return new Date(ts).toLocaleDateString(activeLocale(locale), { month: "short", day: "numeric" });
}

export function clockTime(ts: number | null | undefined, withMs = false, locale?: string) {
  if (!ts) return "";
  return new Date(ts).toLocaleTimeString(activeLocale(locale), {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
    ...(withMs ? { fractionalSecondDigits: 3 } : {}),
  });
}

/** The time of day, with the date unless it is today. */
export function startTime(ts: number, locale?: string, now = new Date()) {
  const date = new Date(ts);
  const time = { hour: "2-digit", minute: "2-digit", hour12: false } as const;
  if (date.toDateString() === now.toDateString()) return date.toLocaleTimeString(activeLocale(locale), time);
  const year = date.getFullYear() === now.getFullYear() ? {} : ({ year: "numeric" } as const);
  return date.toLocaleString(activeLocale(locale), { month: "short", day: "numeric", ...year, ...time });
}

export function formatDuration(ms: number | null | undefined) {
  if (ms == null) return "";
  const seconds = Math.round(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ${seconds % 60}s`;
  return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

export function formatCountdown(ms: number) {
  const seconds = Math.max(0, Math.ceil(ms / 1000));
  const minutes = Math.floor(seconds / 60);
  const rem = seconds % 60;
  return `${minutes}:${String(rem).padStart(2, "0")}`;
}

export function formatTokens(n: number | null | undefined) {
  if (n == null) return "–";
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0).replace(/\.0$/, "")}k`;
  return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}

export function formatBytes(n: number) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10 * 1024 ? 1 : 0).replace(/\.0$/, "")} KB`;
  if (n < 1024 ** 3) return `${(n / (1024 * 1024)).toFixed(1).replace(/\.0$/, "")} MB`;
  return `${(n / 1024 ** 3).toFixed(1).replace(/\.0$/, "")} GB`;
}

export function basename(path: string | null | undefined) {
  if (!path) return "";
  return path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
}

export function tildePath(path: string | null | undefined, home: string | null | undefined) {
  if (!path) return "";
  if (!home) return path;
  const root = home.replace(/[\\/]+$/, "");
  if (!root) return path;
  const next = path[root.length];
  if (path.toLowerCase().startsWith(root.toLowerCase()) && (next === undefined || next === "/" || next === "\\")) return `~${path.slice(root.length)}`;
  return path;
}

export function relativeToCwd(path: string, cwd: string | null | undefined) {
  if (!cwd) return path;
  const normalized = path.replace(/\\/g, "/");
  const root = cwd.replace(/\\/g, "/").replace(/\/$/, "");
  return normalized.toLowerCase().startsWith(`${root.toLowerCase()}/`) ? normalized.slice(root.length + 1) : normalized;
}

/** Agents report versions as `name 1.2.3 (hash)` or plain `1.2.3`; show the number. */
export function shortVersion(version: string | null | undefined) {
  if (!version) return "";
  const match = /\d+(?:\.\d+)+(?:[-+][\w.]+)?/.exec(version);
  return match ? match[0] : version;
}

const WINDOWS_PATH = /^(?:\\\\\?\\|[A-Za-z]:(?:[\\/]|$)|\\\\[^\\])/;

/** Platform-aware canonical key for comparing workspace paths across Windows and POSIX. */
export function normalizePathKey(path: string | null | undefined): string {
  const raw = path?.trim() ?? "";
  if (!raw) return "";
  if (WINDOWS_PATH.test(raw)) {
    let cleaned = raw;
    if (/^\\\\\?\\UNC\\/i.test(cleaned)) cleaned = `\\\\${cleaned.slice(8)}`;
    else if (cleaned.startsWith("\\\\?\\")) cleaned = cleaned.slice(4);
    cleaned = cleaned.replace(/\\/g, "/");
    if (cleaned.length > 3 && !/^\/\/[^/]+\/?$/.test(cleaned)) cleaned = cleaned.replace(/\/+$/, "");
    else if (/^[A-Za-z]:$/.test(cleaned)) cleaned = `${cleaned}/`;
    return cleaned.toLowerCase();
  }
  return raw.length > 1 ? raw.replace(/\/+$/, "") : raw;
}

export function samePath(a: string | null | undefined, b: string | null | undefined): boolean {
  const left = normalizePathKey(a);
  const right = normalizePathKey(b);
  return left !== "" && left === right;
}

export interface ContextLevel {
  percent: number;
  /** Token counts, from agents that report them. */
  tokens?: { used: number; window: number };
}

export function contextLevel(usage: TokenUsage | null | undefined): ContextLevel | null {
  const { contextUsed: used, contextWindow: window, contextPercent } = usage ?? {};
  if (used && window) return { percent: Math.min(100, Math.round((used / window) * 100)), tokens: { used, window } };
  return contextPercent === undefined ? null : { percent: contextPercent };
}
