import type { Attachment } from "./bindings/Attachment";
import type { ContentBlock } from "./types";
import { isMock } from "./client";
import { getSession } from "./session";

/** The core's own limits (`attachments.rs`), checked here first so nothing too large is uploaded. */
export const MAX_IMAGE_BYTES = 20 * 1024 * 1024;
export const MAX_MESSAGE_IMAGE_BYTES = 24 * 1024 * 1024;
export const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

const SCHEME = "verre-attachment:";
const TIMEOUT_MS = 10 * 60_000;

/** `gone`, `tooLarge` and `notImage` are final; anything else may work when tried again. */
export class AttachmentError extends Error {
  constructor(readonly reason: "gone" | "tooLarge" | "notImage" | "network" | "other", message: string) {
    super(message);
  }
}

export function attachmentBlock(id: string, mimeType: string): ContentBlock {
  return { type: "image", mimeType, data: null, uri: `${SCHEME}${id}` };
}

export const attachmentId = (uri: string | null) => (uri?.startsWith(SCHEME) ? uri.slice(SCHEME.length) : null);

async function request<T>(path: string, init: RequestInit, read: (response: Response) => Promise<T>): Promise<T> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS);
  try {
    const session = getSession();
    const response = await fetch(`/api/attachments${path}`, {
      ...init,
      credentials: "same-origin",
      headers: session ? { authorization: `Bearer ${session}` } : {},
      signal: controller.signal,
    }).catch((error: unknown) => {
      throw new AttachmentError("network", String(error));
    });
    if (!response.ok) {
      const reason = ({ 404: "gone", 413: "tooLarge", 415: "notImage" } as const)[response.status] ?? "other";
      throw new AttachmentError(reason, (await response.text().catch(() => "")).trim() || `HTTP ${response.status}`);
    }
    return await read(response);
  } finally {
    clearTimeout(timer);
  }
}

/** Hands an image to the core: its bytes, or the path of a file on the machine running it. */
export async function addAttachment(source: Blob | string): Promise<Attachment> {
  if (isMock) return (await import("~/mock/attachments")).add(source);
  const init = { method: "POST", ...(typeof source === "string" ? {} : { body: source }) };
  const query = typeof source === "string" ? `?${new URLSearchParams({ path: source }).toString()}` : "";
  return request(query, init, (response) => response.json() as Promise<Attachment>);
}

export async function readAttachment(id: string): Promise<Blob> {
  if (isMock) return (await import("~/mock/attachments")).read(id);
  return request(`/${id}`, {}, (response) => response.blob());
}

export async function removeAttachment(id: string): Promise<void> {
  if (isMock) return (await import("~/mock/attachments")).remove(id);
  await request(`/${id}`, { method: "DELETE" }, async () => undefined);
}
