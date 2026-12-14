import type { PushLabels } from "~/api/bindings/PushLabels";
import type { PushStatus } from "~/api/bindings/PushStatus";
import { client } from "~/api/client";
import { type Locale, translate } from "~/i18n";

/** Why this browser cannot turn on push notifications, if it cannot. */
export type PushBlocker = "needs-https" | "install-first" | "unsupported" | "blocked" | null;

const isAppleMobile = () =>
  /iPad|iPhone|iPod/.test(navigator.userAgent) || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);

export function pushBlocker(status: PushStatus | null): PushBlocker {
  if ((status && !status.available) || window.isSecureContext === false) return "needs-https";
  const installed = window.matchMedia?.("(display-mode: standalone)").matches ||
    (navigator as Navigator & { standalone?: boolean }).standalone;
  if (isAppleMobile() && !installed) return "install-first";
  if (!("serviceWorker" in navigator) || !("PushManager" in window) || !("Notification" in window)) {
    return "unsupported";
  }
  if (Notification.permission === "denied") return "blocked";
  return null;
}

function labels(language: Locale): PushLabels {
  return {
    finished: translate(language, "notify.finished"),
    needsInput: translate(language, "notify.needsInput"),
    failed: translate(language, "notify.failed"),
    enabled: translate(language, "settings.pushEnabled"),
  };
}

function base64url(buffer: ArrayBuffer | null): string {
  if (!buffer) return "";
  let binary = "";
  for (const byte of new Uint8Array(buffer)) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function bytes(text: string): Uint8Array<ArrayBuffer> {
  const binary = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
  const out = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) out[index] = binary.charCodeAt(index);
  return out;
}

function sameKey(subscription: PushSubscription, key: string) {
  const current = subscription.options.applicationServerKey;
  return !!current && base64url(current) === key;
}

async function send(subscription: PushSubscription, language: Locale) {
  return client().request("push.subscribe", {
    endpoint: subscription.endpoint,
    p256dh: base64url(subscription.getKey("p256dh")),
    auth: base64url(subscription.getKey("auth")),
    labels: labels(language),
  });
}

/** Asks for permission, subscribes this browser and registers it with the host. */
export async function enablePush(status: PushStatus, language: Locale): Promise<PushStatus> {
  if (!status.publicKey) throw new Error("Push is not available");
  const registration = await navigator.serviceWorker.register("/sw.js");
  await navigator.serviceWorker.ready;
  if ((await Notification.requestPermission()) !== "granted") throw new Error(translate(language, "settings.pushBlocked"));
  let subscription = await registration.pushManager.getSubscription();
  if (subscription && !sameKey(subscription, status.publicKey)) {
    await subscription.unsubscribe();
    subscription = null;
  }
  subscription ??= await registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey: bytes(status.publicKey),
  });
  return send(subscription, language);
}

export async function disablePush(): Promise<PushStatus> {
  const registration = await navigator.serviceWorker?.getRegistration();
  const subscription = await registration?.pushManager.getSubscription();
  await subscription?.unsubscribe().catch(() => undefined);
  return client().request("push.unsubscribe", {});
}

/** Keeps the host's copy of this browser's subscription and labels current. Only a pairing that
 * turned push on is updated: a new pairing in the same browser starts with push off. */
export async function syncPush(language: Locale): Promise<void> {
  if (pushBlocker(null) === "unsupported" || pushBlocker(null) === "install-first") return;
  const status = await client().request("push.status", {});
  if (!status.available || !status.publicKey || !status.subscribed) return;
  const registration = await navigator.serviceWorker.getRegistration();
  const subscription = await registration?.pushManager.getSubscription();
  if (!subscription || Notification.permission !== "granted" || !sameKey(subscription, status.publicKey)) {
    await client().request("push.unsubscribe", {});
    return;
  }
  await send(subscription, language);
}
