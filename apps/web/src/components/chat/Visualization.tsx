import { ExpandIcon } from "lucide-react";
import { type ReactElement, type ReactNode, useEffect, useRef, useState } from "react";
import { client } from "~/api/client";
import { useT } from "~/i18n";
import { Dialog, DialogPopup, DialogTitle } from "../ui/overlay";
import type { VisualizationToken } from "./math";
import { useThreadCwd } from "./threadContext";

function relativeHtml(cwd: string, path: string) {
  const windows = /^[A-Za-z]:[\\/]/.test(cwd);
  if (!windows && (!cwd.startsWith("/") || cwd.startsWith("//"))) return null;
  const file = windows ? path.replaceAll("\\", "/") : path;
  let relative: string;
  if (windows ? /^[A-Za-z]:\//.test(file) : file.startsWith("/")) {
    const root = (windows ? cwd.replaceAll("\\", "/") : cwd).replace(/\/+$/, "") + "/";
    if (windows ? !file.toLowerCase().startsWith(root.toLowerCase()) : !file.startsWith(root)) return null;
    relative = file.slice(root.length);
  } else {
    if (file.startsWith("/") || file.startsWith("~")) return null;
    relative = file.replace(/^(?:\.\/)+/, "");
  }
  if (!relative || /[\\:]/.test(relative) || relative.split("/").some((part) => !part || part === "." || part === ".." || /^\.git$/i.test(part))) return null;
  return relative;
}

type Preview = ReactElement | "preview.loadFailed" | "preview.truncated" | "visualization.unavailable";

async function loadPreview(cwd: string, path: string): Promise<Preview> {
  const { content } = await client().request("workspace.readFile", { cwd, path, workspaceOnly: true });
  if (content.kind !== "text") return "visualization.unavailable";
  if (content.truncated) return "preview.truncated";
  const { readCharts } = await import("./visualizationChart");
  const charts = readCharts(content.text);
  if (!charts) return "visualization.unavailable";
  const { ChartFigure } = await import("./ChartFigure");
  return <div className="grid min-w-0 gap-6">{charts.map((chart, index) => <ChartFigure key={index} chart={chart} />)}</div>;
}

export function Visualization({ visual, streaming, children }: {
  visual: VisualizationToken;
  streaming: boolean;
  children: (path: string) => ReactNode;
}) {
  const t = useT();
  const cwd = useThreadCwd();
  const path = cwd && relativeHtml(cwd, visual.path);
  const host = useRef<HTMLDivElement>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [expanded, setExpanded] = useState(false);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    setPreview(null);
    if (streaming || !path || !cwd) return;
    const element = host.current;
    if (!element) return;
    let cancelled = false;
    const observer = new IntersectionObserver((entries) => {
      if (cancelled || !entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      void loadPreview(cwd, path).then(
        (result) => { if (!cancelled) setPreview(result); },
        () => { if (!cancelled) setPreview("preview.loadFailed"); },
      );
    }, { root: element.closest(".overflow-y-auto"), rootMargin: "300px" });
    observer.observe(element);
    return () => {
      cancelled = true;
      observer.disconnect();
    };
  }, [cwd, path, streaming, attempt]);

  const error = !path ? "visualization.outside" : typeof preview === "string" ? preview : null;
  return (
    <div ref={host} className="my-4 min-w-0 space-y-2">
      {error ? (
        <div className="text-xs text-muted-foreground">
          {t(error)}
          {error === "preview.loadFailed" ? (
            <button type="button" className="ms-2 underline" onClick={() => setAttempt(attempt + 1)}>{t("common.retry")}</button>
          ) : null}
        </div>
      ) : preview ?? <div className="text-xs text-muted-foreground">{t("common.loading")}</div>}
      <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
        {children(path || visual.path)}
        {visual.title ? <span>{visual.title}</span> : null}
        {preview && !error ? (
          <button type="button" className="inline-flex items-center gap-1 hover:text-foreground" onClick={() => setExpanded(true)}>
            <ExpandIcon className="size-3" />{t("image.expand")}
          </button>
        ) : null}
      </div>
      {expanded && !error ? (
        <Dialog open onOpenChange={setExpanded}>
          <DialogPopup className={visual.wide ? "max-w-5xl" : "max-w-3xl"}>
            <div className="max-h-[85dvh] overflow-y-auto p-5">
              <DialogTitle className="mb-4 pe-8">{visual.title || visual.path.split(/[\\/]/).at(-1)}</DialogTitle>
              {preview}
            </div>
          </DialogPopup>
        </Dialog>
      ) : null}
    </div>
  );
}
