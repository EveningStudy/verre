import { AttachmentError, attachmentId, IMAGE_TYPES } from "~/api/attachments";
import type { Attachment } from "~/api/bindings/Attachment";
import type { ContentBlock } from "~/api/types";

const PIXEL = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const images = new Map<string, Blob>();
let seq = 0;

export async function add(source: Blob | string): Promise<Attachment> {
  const image = typeof source === "string" ? await (await fetch(`data:image/png;base64,${PIXEL}`)).blob() : source;
  if (!IMAGE_TYPES.includes(image.type)) throw new AttachmentError("notImage", "Not an image");
  const id = (++seq).toString(16).padStart(32, "0");
  images.set(id, image);
  return { id, mimeType: image.type, sizeBytes: image.size };
}

export function read(id: string): Blob {
  const image = images.get(id);
  if (!image) throw new AttachmentError("gone", "No longer available");
  return image;
}

export function remove(id: string) {
  images.delete(id);
}

export async function resolve(content: ContentBlock[]): Promise<ContentBlock[]> {
  return Promise.all(content.map(async (block) => {
    const id = block.type === "image" ? attachmentId(block.uri) : null;
    if (block.type !== "image" || !id) return block;
    const bytes = new Uint8Array(await read(id).arrayBuffer());
    let binary = "";
    for (const byte of bytes) binary += String.fromCharCode(byte);
    return { ...block, data: btoa(binary), uri: null };
  }));
}
