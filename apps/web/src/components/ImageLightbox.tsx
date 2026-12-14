import { Dialog as DialogPrimitive } from "@base-ui/react/dialog";
import { CheckIcon, CopyIcon, DownloadIcon, XIcon, ZoomInIcon, ZoomOutIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { useT } from "~/i18n";
import { saveBlob } from "~/lib/download";
import { cn } from "~/lib/utils";
import { actions, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Button } from "./ui/button";
import { Tip } from "./ui/overlay";

async function imageToPngBlob(src: string): Promise<Blob> {
  const response = await fetch(src);
  const raw = await response.blob();
  if (raw.type === "image/png") return raw;
  const bitmap = await createImageBitmap(raw);
  try {
    const canvas = document.createElement("canvas");
    canvas.width = bitmap.width;
    canvas.height = bitmap.height;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Canvas unavailable");
    ctx.drawImage(bitmap, 0, 0);
    return await new Promise<Blob>((resolve, reject) => {
      canvas.toBlob((blob) => (blob ? resolve(blob) : reject(new Error("Encode failed"))), "image/png");
    });
  } finally {
    bitmap.close();
  }
}

const IMAGE_MIME_EXT: Record<string, string> = {
  "image/png": "png",
  "image/jpeg": "jpg",
  "image/jpg": "jpg",
  "image/webp": "webp",
  "image/gif": "gif",
  "image/avif": "avif",
  "image/bmp": "bmp",
  "image/svg+xml": "svg",
  "image/x-icon": "ico",
  "image/vnd.microsoft.icon": "ico",
};

function imageExtension(mime: string) {
  const normalized = mime.split(";", 1)[0]?.trim().toLowerCase() ?? "";
  return IMAGE_MIME_EXT[normalized] ?? "png";
}

export function ImageLightbox() {
  const t = useT();
  const lightbox = useStore((s) => s.lightbox);
  const [zoomed, setZoomed] = useState(false);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    setZoomed(false);
    setCopied(false);
  }, [lightbox?.src]);

  const copyImage = async () => {
    if (!lightbox) return;
    if (typeof ClipboardItem === "undefined" || !navigator.clipboard?.write) {
      toast.info(t("image.copyUnsupported"));
      return;
    }
    try {
      const png = await imageToPngBlob(lightbox.src);
      await navigator.clipboard.write([new ClipboardItem({ "image/png": png })]);
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    } catch {
      toast.error(t("image.copyFailed"));
    }
  };

  const downloadImage = async () => {
    if (!lightbox) return;
    try {
      const response = await fetch(lightbox.src);
      if (!response.ok) throw new Error("HTTP " + response.status);
      const blob = await response.blob();
      if (!blob.type.startsWith("image/")) throw new Error("Not an image");
      const ext = imageExtension(blob.type);
      const name = lightbox.filename || "image";
      await saveBlob(/\.(png|jpe?g|webp|gif|avif|bmp|ico|svg)$/i.test(name) ? name : `${name}.${ext}`, blob);
    } catch (error) {
      toast.error(errorMessage(error));
    }
  };

  return (
    <DialogPrimitive.Root open={!!lightbox} onOpenChange={(open) => !open && actions.closeLightbox()}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Backdrop className="fixed inset-0 z-[100] bg-black/80 backdrop-blur-xs transition-opacity duration-150 data-ending-style:opacity-0 data-starting-style:opacity-0" />
        <DialogPrimitive.Popup className="fixed inset-0 z-[101] flex flex-col outline-none transition-opacity duration-150 data-ending-style:opacity-0 data-starting-style:opacity-0">
          <DialogPrimitive.Title className="sr-only">{lightbox?.alt || t("item.image")}</DialogPrimitive.Title>
          <div className="pointer-events-none fixed top-[max(0.75rem,env(safe-area-inset-top))] right-3 z-10 flex items-center gap-1">
            <div className="pointer-events-auto flex items-center gap-0.5 rounded-xl border border-white/15 bg-black/70 p-1 text-white shadow-lg backdrop-blur-md">
              <Tip label={zoomed ? t("image.fit") : t("image.actualSize")}>
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className="text-white/85 hover:bg-white/15 hover:text-white"
                  aria-label={zoomed ? t("image.fit") : t("image.actualSize")}
                  onClick={() => setZoomed((value) => !value)}
                >
                  {zoomed ? <ZoomOutIcon /> : <ZoomInIcon />}
                </Button>
              </Tip>
              <Tip label={copied ? t("common.copied") : t("image.copy")}>
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className="text-white/85 hover:bg-white/15 hover:text-white"
                  aria-label={t("image.copy")}
                  onClick={() => void copyImage()}
                >
                  {copied ? <CheckIcon /> : <CopyIcon />}
                </Button>
              </Tip>
              <Tip label={t("image.download")}>
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className="text-white/85 hover:bg-white/15 hover:text-white"
                  aria-label={t("image.download")}
                  onClick={() => void downloadImage()}
                >
                  <DownloadIcon />
                </Button>
              </Tip>
              <Tip label={t("common.close")}>
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className="text-white/85 hover:bg-white/15 hover:text-white"
                  aria-label={t("common.close")}
                  onClick={actions.closeLightbox}
                >
                  <XIcon />
                </Button>
              </Tip>
            </div>
          </div>
          <div
            className="flex min-h-0 flex-1 items-center justify-center overflow-auto p-6 sm:p-10"
            onClick={(event) => {
              if (event.target === event.currentTarget) actions.closeLightbox();
            }}
          >
            {lightbox ? (
              <img
                src={lightbox.src}
                alt={lightbox.alt || t("item.image")}
                onClick={() => setZoomed((value) => !value)}
                className={cn(
                  "rounded-lg bg-background/5 shadow-2xl transition-transform select-none",
                  zoomed ? "max-w-none cursor-zoom-out" : "max-h-[86vh] max-w-[92vw] cursor-zoom-in object-contain",
                )}
              />
            ) : null}
          </div>
        </DialogPrimitive.Popup>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
