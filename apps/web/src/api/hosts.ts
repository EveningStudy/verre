/** The saved host this page shows, or null for the machine that serves the page. It is fixed for
 * the life of the page: switching loads the page again, so no state of one host reaches another. */
export const hostId = parseHostId(new URLSearchParams(globalThis.location?.search ?? "").get("host"));

function parseHostId(value: string | null) {
  return value && /^[0-9a-f]{16}$/.test(value) ? value : null;
}

/** Where a host's HTTP and WebSocket API is reached. Other hosts go through the local core. */
export function apiBase(id: string | null = hostId) {
  return id ? `/api/hosts/${id}` : "/api";
}

export function hostUrl(id: string | null, threadId?: string) {
  const query = new URLSearchParams(location.search);
  for (const key of ["project", "agent", "host"]) query.delete(key);
  if (id) query.set("host", id);
  const search = query.toString();
  return `${threadId ? `/t/${encodeURIComponent(threadId)}` : "/"}${search ? `?${search}` : ""}`;
}

/** Keeps what the browser stores for each host apart. */
export function hostKey(key: string, id: string | null = hostId) {
  return id ? `${key}:${id}` : key;
}
