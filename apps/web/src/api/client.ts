import { PROTOCOL_VERSION, type AuthApi, type Transport } from "./protocol";
import { getSession } from "./session";
import { hostId } from "./hosts";
import { HostTransport } from "./HostTransport";
import { WsTransport, fetchWorkspacePdf as fetchPdfHttp, httpAuth, wsUrl } from "./ws";

export const isMock =
  import.meta.env.VITE_MOCK === "1" || new URLSearchParams(location.search).get("mock") === "1";

/** How long a host that is only watched in the background waits between attempts to reach it. */
const WATCH_BACKOFF_MS = 60_000;

let create: ((id: string | null) => Transport) | null = null;
const connections = new Map<string | null, Transport>();
let transport: Transport | null = null;
let auth: AuthApi = httpAuth;

/** Picks the real core or the in-browser mock once, before anything else runs. */
export async function initClient() {
  if (isMock) {
    const mock = await import("~/mock/MockTransport");
    create = (id) => new mock.MockTransport(id);
    auth = mock.mockAuth;
  } else {
    const hello = () => {
      const session = getSession();
      return { clientName: "verre-web", protocolVersion: PROTOCOL_VERSION, ...(session ? { session } : {}) };
    };
    create = (id) => new WsTransport(wsUrl(id), hello, id === hostId ? undefined : WATCH_BACKOFF_MS);
  }
  transport = hostId ? new HostTransport(connection(null), connection(hostId)) : connection(null);
}

/** The one connection to a host, or with null to the core that serves the page. */
export function connection(id: string | null): Transport {
  let found = connections.get(id);
  if (!found) {
    if (!create) throw new Error("client not initialised");
    found = create(id);
    connections.set(id, found);
  }
  return found;
}

export function closeConnection(id: string) {
  connections.get(id)?.stop();
  connections.delete(id);
}

/** The host this window shows, with this device's own features served locally. */
export function client(): Transport {
  if (!transport) throw new Error("client not initialised");
  return transport;
}

export function authApi(): AuthApi {
  return auth;
}

const MOCK_PDF = [
  "%PDF-1.4",
  "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj",
  "2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj",
  "3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj",
  "4 0 obj << /Length 44 >> stream",
  "BT /F1 18 Tf 40 80 Td (Verre PDF Preview) Tj ET",
  "endstream endobj",
  "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj",
  "xref",
  "0 6",
  "0000000000 65535 f\r",
  "0000000009 00000 n\r",
  "0000000058 00000 n\r",
  "0000000115 00000 n\r",
  "0000000241 00000 n\r",
  "0000000335 00000 n\r",
  "trailer << /Size 6 /Root 1 0 R >>",
  "startxref",
  "405",
  "%%EOF",
].join("\n");

export async function fetchWorkspacePdf(cwd: string, path: string, signal?: AbortSignal): Promise<Blob> {
  if (isMock) return new Blob([MOCK_PDF], { type: "application/pdf" });
  return fetchPdfHttp(cwd, path, signal);
}
