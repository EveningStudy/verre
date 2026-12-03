const KEY = "verre:session";
const REMOTE_KEY = "verre:remote-session";
const LOOPBACK = new Set(["localhost", "127.0.0.1", "[::1]"]);
let memory: string | null = null;

/** A paired browser may keep its session; the host's own loopback page signs in with the local token. */
function remembersRemote() {
  return location.protocol === "https:" || !LOOPBACK.has(location.hostname);
}

export function newPairingSession(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(48));
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 32)}.${hex.slice(32)}`;
}

export function takeLocalToken(): string | null {
  const match = /^#token=([^&]+)/.exec(location.hash);
  if (!match) return null;
  history.replaceState(null, "", `${location.pathname}${location.search}`);
  return match[1] ?? null;
}

export function getSession(): string | null {
  return readSession("sessionStorage", KEY) ??
    (remembersRemote() ? readSession("localStorage", REMOTE_KEY) : null) ??
    memory;
}

export function pairedDraftStorageKey(session: string | null): string | null {
  const id = session?.match(/^([a-f0-9]{32})\.[a-f0-9]{64}$/)?.[1];
  return id ? `verre:remote-drafts:${id}` : null;
}

function readSession(storage: "sessionStorage" | "localStorage", key: string) {
  try {
    return window[storage].getItem(key);
  } catch {
    return null;
  }
}

export function setSession(session: string, rememberRemote: boolean) {
  memory = session;
  if (rememberRemote && remembersRemote()) {
    try {
      localStorage.setItem(REMOTE_KEY, session);
      sessionStorage.removeItem(KEY);
      return;
    } catch {
      // Use tab storage if the browser blocks persistent storage.
    }
  }
  try {
    sessionStorage.setItem(KEY, session);
  } catch {
    // The in-memory session still works with storage disabled.
  }
}

export function clearSession(session: string | null) {
  if (!session) return;
  if (memory === session) memory = null;
  removeMatchingSession("sessionStorage", KEY, session);
  if (remembersRemote()) removeMatchingSession("localStorage", REMOTE_KEY, session);
  const draftsKey = pairedDraftStorageKey(session);
  if (draftsKey) {
    try {
      sessionStorage.removeItem(draftsKey);
    } catch {
      return;
    }
  }
}

function removeMatchingSession(storage: "sessionStorage" | "localStorage", key: string, session: string) {
  try {
    if (window[storage].getItem(key) === session) window[storage].removeItem(key);
  } catch {
    // The browser can block storage access.
  }
}
