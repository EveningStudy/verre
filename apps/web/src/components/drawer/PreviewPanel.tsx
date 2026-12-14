import { CodeIcon, CopyIcon, DownloadIcon, EyeIcon, FileIcon, FolderOpenIcon, MoreHorizontalIcon, RefreshCwIcon, XIcon } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { client, fetchWorkspacePdf } from "~/api/client";
import type { WorkspaceFileResult } from "~/api/types";
import { useT } from "~/i18n";
import { saveBlob } from "~/lib/download";
import { basename, formatBytes } from "~/lib/format";
import { cn, copyText } from "~/lib/utils";
import { actions, useIsLocalDesktop } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { useHighlighter } from "../chat/highlight";
import { Markdown } from "../chat/Markdown";
import { Button } from "../ui/button";
import { Menu, MenuItem, MenuPopup, MenuTrigger, Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { DrawerHeader } from "./DrawerHeader";

const EXECUTABLE = /\.(?:exe|msi|dll|dmg|appimage|so|dylib|pkg|deb|rpm|iso)$/i;
const PER_LINE_LIMIT = 4000;

function supportsInlinePdf(): boolean {
  if (typeof navigator === "undefined") return false;
  if ("pdfViewerEnabled" in navigator && navigator.pdfViewerEnabled === false) return false;
  if (window.matchMedia?.("(pointer: coarse)").matches) return false;
  // WebKitGTK on Linux renders blank or triggers download for inline PDFs in iframes.
  if (/Linux/i.test(navigator.userAgent) && /AppleWebKit/i.test(navigator.userAgent) && !/Chrome|Edg/i.test(navigator.userAgent)) {
    return false;
  }
  return true;
}

function SvgPreview({ text, name }: { text: string; name: string }) {
  const t = useT();
  const [safeSvg, setSafeSvg] = useState<string | null>(null);
  const [url, setUrl] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    let blobUrl: string | null = null;
    setUrl(null);
    setSafeSvg(null);
    void import("dompurify").then(({ default: DOMPurify }) => {
      if (cancelled) return;
      const sanitized = DOMPurify.sanitize(text, {
        USE_PROFILES: { svg: true, svgFilters: true },
        FORBID_TAGS: ["script", "foreignObject", "iframe", "object", "embed"],
        FORBID_ATTR: ["href", "xlink:href"],
      });
      if (!sanitized.trim()) return;
      blobUrl = URL.createObjectURL(new Blob([sanitized], { type: "image/svg+xml" }));
      setSafeSvg(sanitized);
      setUrl(blobUrl);
    });
    return () => {
      cancelled = true;
      if (blobUrl) URL.revokeObjectURL(blobUrl);
    };
  }, [text]);

  if (!url || !safeSvg) return null;
  return (
    <div className="flex min-h-full items-center justify-center p-4">
      <button
        type="button"
        aria-label={t("image.expand")}
        onClick={() => {
          const copyUrl = URL.createObjectURL(new Blob([safeSvg], { type: "image/svg+xml" }));
          actions.openLightbox({ src: copyUrl, alt: name, filename: name, revokeOnClose: true });
        }}
        className="cursor-zoom-in rounded-lg outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <img src={url} alt={name} className="max-h-[75vh] max-w-full rounded-lg border bg-card/60 p-4 object-contain" />
      </button>
    </div>
  );
}

function PdfPreview({ cwd, path, name, local }: { cwd: string; path: string; name: string; local: boolean }) {
  const t = useT();
  const [state, setState] = useState<{ loading: true } | { loading: false; url: string; error: null } | { loading: false; url: null; error: string }>({ loading: true });
  const [attempt, setAttempt] = useState(0);
  const inline = useMemo(() => supportsInlinePdf(), []);

  useEffect(() => {
    const controller = new AbortController();
    let blobUrl: string | null = null;
    setState({ loading: true });
    fetchWorkspacePdf(cwd, path, controller.signal)
      .then((blob) => {
        if (controller.signal.aborted) return;
        blobUrl = URL.createObjectURL(blob);
        setState({ loading: false, url: blobUrl, error: null });
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted) return;
        setState({ loading: false, url: null, error: errorMessage(error) });
      });
    return () => {
      controller.abort();
      if (blobUrl) URL.revokeObjectURL(blobUrl);
    };
  }, [cwd, path, attempt]);

  if (state.loading) {
    return (
      <div className="flex justify-center py-10">
        <Spinner className="text-muted-foreground" />
      </div>
    );
  }
  if (state.error !== null) {
    return (
      <div className="flex flex-col items-center gap-3 px-6 py-10 text-center">
        <p className="text-sm text-muted-foreground">{t("preview.loadFailed")}</p>
        <p className="max-w-full break-words text-xs text-destructive-foreground">{state.error}</p>
        <Button size="xs" variant="outline" onClick={() => setAttempt((n) => n + 1)}>
          <RefreshCwIcon />
          {t("common.retry")}
        </Button>
      </div>
    );
  }
  if (!inline) {
    return (
      <div className="flex min-h-full items-center justify-center p-6">
        <div className="flex max-w-sm flex-col items-center gap-3 rounded-xl border bg-muted/40 px-5 py-6 text-center">
          <p className="text-sm text-muted-foreground">{t("preview.pdfFallback")}</p>
          <div className="flex flex-wrap justify-center gap-2">
            <Button
              size="sm"
              variant="outline"
              onClick={() => {
                const pdfName = /\.pdf$/i.test(name) ? name : `${name}.pdf`;
                void fetch(state.url).then((response) => response.blob())
                  .then((blob) => saveBlob(pdfName, blob))
                  .catch((error) => toast.error(errorMessage(error)));
              }}
            >
              <DownloadIcon />
              {t("preview.downloadPdf")}
            </Button>
            {local ? (
              <Button size="sm" variant="default" onClick={() => void actions.openExternal(cwd, "editor", path)}>
                <FolderOpenIcon />
                {t("open.editor")}
              </Button>
            ) : null}
          </div>
        </div>
      </div>
    );
  }
  return <iframe src={state.url} title={name} className="block h-full min-h-[70vh] w-full border-0 bg-background" />;
}

type LoadState = { loading: true } | { loading: false; result: WorkspaceFileResult; error: null } | { loading: false; result: null; error: string };

/** Splits highlight.js output into lines, closing and reopening spans that cross a line break. */
function splitHighlighted(html: string) {
  const lines: string[] = [];
  const open: string[] = [];
  let current = "";
  let last = 0;
  for (const match of html.matchAll(/<span[^>]*>|<\/span>|\n/g)) {
    const index = match.index ?? 0;
    current += html.slice(last, index);
    last = index + match[0].length;
    if (match[0] === "\n") {
      lines.push(current + "</span>".repeat(open.length));
      current = open.join("");
    } else if (match[0] === "</span>") {
      open.pop();
      current += match[0];
    } else {
      open.push(match[0]);
      current += match[0];
    }
  }
  lines.push(current + html.slice(last));
  return lines;
}

function dropTrailingEmpty(lines: string[]) {
  return lines.length > 1 && lines.at(-1) === "" ? lines.slice(0, -1) : lines;
}

function SourceView({ text, language, line }: { text: string; language: string | undefined; line?: number }) {
  const highlight = useHighlighter();
  const targetRef = useRef<HTMLDivElement>(null);
  const plain = useMemo(() => dropTrailingEmpty(text.split("\n")), [text]);
  const html = useMemo(() => {
    if (!highlight || !language) return null;
    const whole = highlight(text, language);
    if (whole !== null) {
      const lines = dropTrailingEmpty(splitHighlighted(whole));
      if (lines.length === plain.length) return lines;
    }
    if (plain.length > PER_LINE_LIMIT) return null;
    const perLine = plain.map((source) => highlight(source, language));
    return perLine.every((entry) => entry !== null) ? (perLine as string[]) : null;
  }, [highlight, text, language, plain]);

  useEffect(() => {
    if (line) targetRef.current?.scrollIntoView({ block: "center", behavior: "smooth" });
  }, [line, text]);

  const gutter = `${String(plain.length).length + 1}ch`;
  return (
    <div className="code-wrap-block min-w-max py-2 font-mono text-xs leading-5">
      {plain.map((source, index) => {
        const number = index + 1;
        const target = number === line;
        const lineHtml = html?.[index];
        return (
          <div
            key={index}
            ref={target ? targetRef : undefined}
            className={cn("flex border-l-2 border-transparent", target && "border-info bg-info/15")}
          >
            <span style={{ width: gutter }} className="shrink-0 select-none ps-2 pe-3 text-right tabular-nums text-muted-foreground/60 box-content">
              {number}
            </span>
            {lineHtml !== undefined ? (
              <span className="code-wrap-line min-w-0 whitespace-pre pe-4" dangerouslySetInnerHTML={{ __html: lineHtml || " " }} />
            ) : (
              <span className="code-wrap-line min-w-0 whitespace-pre pe-4">{source || " "}</span>
            )}
          </div>
        );
      })}
    </div>
  );
}

/** Read-only preview of one workspace file: source with line numbers, rendered Markdown or an image. */
export function PreviewPanel({ cwd, path, line }: { cwd: string; path: string; line?: number }) {
  const t = useT();
  const local = useIsLocalDesktop();
  const [state, setState] = useState<LoadState>({ loading: true });
  const [attempt, setAttempt] = useState(0);
  const [mode, setMode] = useState<"preview" | "source">("preview");

  useEffect(() => {
    let cancelled = false;
    setState({ loading: true });
    client()
      .request("workspace.readFile", { cwd, path })
      .then((result) => !cancelled && setState({ loading: false, result, error: null }))
      .catch((error: unknown) => !cancelled && setState({ loading: false, result: null, error: errorMessage(error) }));
    return () => {
      cancelled = true;
    };
  }, [cwd, path, attempt]);

  const result = state.loading ? null : state.result;
  const content = result?.content;
  const folder = content?.kind === "directory";

  useEffect(() => {
    if (!folder || !local) return;
    void actions.openExternal(cwd, "folder", path);
    actions.closeDrawer();
  }, [folder, local, cwd, path]);
  const isMarkdown = content?.kind === "text" && content.language === "markdown";
  const isSvg = content?.kind === "text" && /\.svg$/i.test(path) && !content.truncated;
  const hasRenderedView = isMarkdown || isSvg;
  const name = basename(path) || path;
  const copyPath = () => void copyText(result?.resolvedPath ?? path).then((ok) => ok && toast.success(t("common.copied")));
  const language = content?.kind === "text" ? (content.language ?? path.split(".").at(-1)) : undefined;
  const fileActions = [
    local ? { id: "reveal", label: t("open.reveal"), icon: <FolderOpenIcon />, run: () => void actions.openExternal(cwd, "folder", path) } : null,
    local && !EXECUTABLE.test(path)
      ? { id: "editor", label: t("open.editor"), icon: <CodeIcon />, run: () => void actions.openExternal(cwd, "editor", path, line) }
      : null,
    { id: "copy", label: t("open.copyFilePath"), icon: <CopyIcon />, run: copyPath },
  ].filter((action) => action !== null);
  /** In a narrow drawer the file actions fold into one menu so the bar keeps room for the name. */
  const foldable = fileActions.length > 1;
  const rendered = mode === "preview";

  useEffect(() => {
    if (hasRenderedView && line) setMode("source");
  }, [hasRenderedView, line]);

  return (
    <>
      <DrawerHeader>
        <FileIcon className="size-4 shrink-0 text-muted-foreground" />
        <span className="min-w-0 truncate text-sm font-medium" title={result?.resolvedPath ?? path}>
          {name}
        </span>
        {result ? (
          <span className="shrink-0 rounded-md bg-muted px-1.5 py-0.5 text-2xs tabular-nums text-muted-foreground @max-[20rem]:hidden">
            {formatBytes(result.sizeBytes)}
          </span>
        ) : null}
        <div className="ms-auto flex shrink-0 items-center gap-0.5">
          {hasRenderedView ? (
            <Tip label={t("preview.rendered")}>
              <Button
                size="icon-sm"
                variant="ghost"
                aria-label={t("preview.rendered")}
                aria-pressed={rendered}
                className={cn(rendered && "bg-accent text-foreground")}
                onClick={() => setMode(rendered ? "source" : "preview")}
              >
                <EyeIcon />
              </Button>
            </Tip>
          ) : null}
          {fileActions.map((action) => (
            <Tip key={action.id} label={action.label}>
              <Button size="icon-sm" variant="ghost" aria-label={action.label} className={cn(foldable && "@max-[16rem]:hidden")} onClick={action.run}>
                {action.icon}
              </Button>
            </Tip>
          ))}
          {foldable ? (
            <Menu>
              <Tip label={t("thread.more")}>
                <MenuTrigger render={<Button size="icon-sm" variant="ghost" aria-label={t("thread.more")} className="hidden @max-[16rem]:inline-flex" />}>
                  <MoreHorizontalIcon />
                </MenuTrigger>
              </Tip>
              <MenuPopup align="end" className="w-56">
                {fileActions.map((action) => (
                  <MenuItem key={action.id} onClick={action.run}>
                    {action.icon}
                    {action.label}
                  </MenuItem>
                ))}
              </MenuPopup>
            </Menu>
          ) : null}
          <Tip label={t("common.close")}>
            <Button size="icon-sm" variant="ghost" aria-label={t("common.close")} onClick={actions.closeDrawer}>
              <XIcon />
            </Button>
          </Tip>
        </div>
      </DrawerHeader>
      <div className="min-h-0 flex-1 overflow-auto">
        {state.loading ? (
          <div className="flex justify-center py-10">
            <Spinner className="text-muted-foreground" />
          </div>
        ) : state.error !== null ? (
          <div className="flex flex-col items-center gap-3 px-6 py-10 text-center">
            <p className="text-sm text-muted-foreground">{t("preview.loadFailed")}</p>
            <p className="max-w-full break-words text-xs text-destructive-foreground">{state.error}</p>
            <Button size="xs" variant="outline" onClick={() => setAttempt((n) => n + 1)}>
              <RefreshCwIcon />
              {t("common.retry")}
            </Button>
          </div>
        ) : content?.kind === "text" ? (
          <>
            {isMarkdown && mode === "preview" ? (
              <div className="px-5 py-4 text-sm leading-relaxed">
                <Markdown text={content.text} />
              </div>
            ) : isSvg && mode === "preview" ? (
              <SvgPreview text={content.text} name={name} />
            ) : (
              <SourceView text={content.text} language={language} line={line} />
            )}
            {content.truncated ? (
              <p className="sticky bottom-0 border-t bg-background/95 px-4 py-1.5 text-xs text-muted-foreground">{t("preview.truncated")}</p>
            ) : null}
          </>
        ) : content?.kind === "image" ? (
          <div className="flex min-h-full items-center justify-center p-4">
            <button
              type="button"
              aria-label={t("image.expand")}
              onClick={() =>
                actions.openLightbox({
                  src: `data:${content.mimeType};base64,${content.base64}`,
                  alt: name,
                  filename: name,
                })
              }
              className="cursor-zoom-in rounded-lg outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <img
                src={`data:${content.mimeType};base64,${content.base64}`}
                alt={path}
                className="max-h-[75vh] max-w-full rounded-lg border object-contain"
              />
            </button>
          </div>
        ) : content?.kind === "pdf" ? (
          <PdfPreview cwd={cwd} path={path} name={name} local={local} />
        ) : folder ? (
          <div className="flex min-h-full items-center justify-center p-6">
            <div className="max-w-sm rounded-xl border bg-muted/40 px-4 py-6 text-center text-sm text-muted-foreground">{t("preview.folder")}</div>
          </div>
        ) : content?.kind === "unsupported" ? (
          <div className="flex min-h-full items-center justify-center p-6">
            <div className="max-w-sm rounded-xl border bg-muted/40 px-4 py-6 text-center text-sm text-muted-foreground">{content.reason}</div>
          </div>
        ) : null}
      </div>
    </>
  );
}
