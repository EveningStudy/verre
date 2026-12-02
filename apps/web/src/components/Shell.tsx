import { Dialog as DialogPrimitive } from "@base-ui/react/dialog";
import { CircleAlertIcon, CircleCheckIcon, InfoIcon, PanelLeftIcon, PanelLeftOpenIcon, WifiOffIcon, XIcon } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { useT } from "~/i18n";
import { getDesktopChrome } from "~/lib/desktopChrome";
import { samePath } from "~/lib/format";
import { cn, isMac } from "~/lib/utils";
import { clampSidebarWidth, SIDEBAR_DEFAULT, SIDEBAR_MIN, setSidebarCollapsed, setSidebarWidth, setUiZoom, usePrefs } from "~/state/prefs";
import { actions, useStore } from "~/state/store";
import { dismiss, toast, useToasts } from "~/state/toast";
import { CommandPalette } from "./CommandPalette";
import { EmptyState } from "./EmptyState";
import { SettingsView } from "./settings/SettingsView";
import { NewThread } from "./chat/NewThread";
import { ThreadView } from "./chat/ThreadView";
import { SidebarContent, isQuickChatPath, isScratchOrTempPath } from "./sidebar/Sidebar";
import { Button } from "./ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle, Tip } from "./ui/overlay";
import { WindowControls } from "./WindowChrome";

/** Whether page headers need to show on desktop to hold the expand-sidebar button. */
export function useSidebarCollapsed() {
  return usePrefs((s) => s.sidebarCollapsed);
}

/** Opens the drawer sidebar on small screens and, when the desktop sidebar is collapsed, expands it. */
export function MobileSidebarButton({ className }: { className?: string }) {
  const t = useT();
  const collapsed = useSidebarCollapsed();
  return (
    <>
      <Button
        size="icon-sm"
        variant="ghost"
        className={cn("-ms-1.5 md:hidden", className)}
        aria-label={t("sidebar.toggle")}
        onClick={() => useStore.setState({ mobileSidebarOpen: true })}
      >
        <PanelLeftIcon />
      </Button>
      {collapsed ? (
        <Tip label={`${t("sidebar.expand")} · ${isMac ? "⌘B" : "Ctrl B"}`} side="bottom">
          <Button size="icon-sm" variant="ghost" className={cn("-ms-1.5 max-md:hidden", className)} aria-label={t("sidebar.expand")} onClick={actions.toggleSidebar}>
            <PanelLeftOpenIcon />
          </Button>
        </Tip>
      ) : null}
    </>
  );
}

function MobileSidebar() {
  const open = useStore((s) => s.mobileSidebarOpen);
  return (
    <DialogPrimitive.Root open={open} onOpenChange={(next) => useStore.setState({ mobileSidebarOpen: next })}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Backdrop className="fixed inset-0 z-50 bg-black/40 transition-opacity duration-200 data-ending-style:opacity-0 data-starting-style:opacity-0 md:hidden" />
        <DialogPrimitive.Popup className="fixed inset-y-0 left-0 z-50 w-[min(20rem,calc(100vw-3rem))] border-r bg-sidebar pt-[env(safe-area-inset-top)] text-sidebar-foreground shadow-xl outline-none transition-transform duration-250 ease-(--ease-drawer) data-ending-style:-translate-x-full data-starting-style:-translate-x-full md:hidden">
          <SidebarContent />
        </DialogPrimitive.Popup>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}

function ConnectionBanner() {
  const t = useT();
  const connection = useStore((s) => s.connection);
  const loaded = useStore((s) => s.threadsLoaded);
  if (connection === "open") return null;
  return (
    <div className="pointer-events-none fixed inset-x-0 top-[calc(env(safe-area-inset-top)+0.75rem)] z-[60] flex justify-center">
      <div className="dropdown-glass flex items-center gap-2 rounded-full px-3 py-1.5 text-xs font-medium shadow-lg">
        <WifiOffIcon className="size-3.5 text-warning-foreground" />
        {loaded ? t("conn.lost") : t("conn.connecting")}
      </div>
    </div>
  );
}

function DetachConfirm() {
  const t = useT();
  const prompt = useStore((s) => s.detachPrompt);
  if (!prompt) return null;
  const release = () => {
    actions.dismissDetachPrompt();
    void actions.detach(prompt.threadId, true).then((done) => done && toast.info(t("thread.detached")));
  };
  return (
    <Dialog open onOpenChange={(open) => !open && actions.dismissDetachPrompt()}>
      <DialogPopup className="max-w-md">
        <div className="flex flex-col gap-4 p-5">
          <div className="flex flex-col gap-1.5 pe-8">
            <DialogTitle>{t("thread.detachBackgroundTitle")}</DialogTitle>
            <DialogDescription>{t("thread.detachBackgroundBody")}</DialogDescription>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="ghost" onClick={() => actions.dismissDetachPrompt()}>
              {t("common.cancel")}
            </Button>
            <Button variant="destructive" onClick={release}>
              {t("thread.detachBackgroundConfirm")}
            </Button>
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}

function Toasts() {
  const toasts = useToasts((s) => s.toasts);
  return (
    <div className="pointer-events-none fixed inset-x-0 bottom-[calc(env(safe-area-inset-bottom)+1rem)] z-[150] flex flex-col items-center gap-2 px-4 sm:right-4 sm:left-auto sm:items-end">
      {toasts.map((toast) => {
        const Icon = toast.kind === "error" ? CircleAlertIcon : toast.kind === "success" ? CircleCheckIcon : InfoIcon;
        return (
          <div key={toast.id} className="dropdown-glass pointer-events-auto flex max-w-sm items-center gap-2 rounded-xl px-3 py-2.5 text-sm shadow-lg">
            <Icon className={cn("size-4 shrink-0", toast.kind === "error" ? "text-error" : toast.kind === "success" ? "text-success" : "text-info")} />
            <span className="min-w-0 flex-1">{toast.text}</span>
            {toast.action ? (
              <button
                type="button"
                onClick={() => {
                  toast.action?.onClick();
                  dismiss(toast.id);
                }}
                className="shrink-0 rounded-md px-2 py-0.5 text-xs font-medium text-primary hover:bg-accent"
              >
                {toast.action.label}
              </button>
            ) : null}
            <button type="button" onClick={() => dismiss(toast.id)} className="shrink-0 text-muted-foreground hover:text-foreground">
              <XIcon className="size-3.5" />
            </button>
          </div>
        );
      })}
    </div>
  );
}

function overlayOpen() {
  return document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]') !== null;
}

export function Shell() {
  const t = useT();
  const route = useStore((s) => s.route);
  const collapsed = useSidebarCollapsed();
  const savedWidth = usePrefs((s) => s.sidebarWidth);
  const [dragWidth, setDragWidth] = useState<number | null>(null);
  const [previewCollapse, setPreviewCollapse] = useState(false);
  const dragRef = useRef<{ x: number; width: number } | null>(null);
  const shellRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const viewport = window.visualViewport;
    const shell = shellRef.current;
    if (!viewport || !shell) return;

    const fitViewport = () => {
      if (viewport.scale === 1 && viewport.height > 0 && viewport.height < window.innerHeight - 1) {
        shell.style.setProperty("--verre-viewport-height", `${viewport.height}px`);
        shell.style.setProperty("--verre-viewport-top", `${viewport.offsetTop}px`);
      } else {
        shell.style.removeProperty("--verre-viewport-height");
        shell.style.removeProperty("--verre-viewport-top");
      }
    };
    fitViewport();
    viewport.addEventListener("resize", fitViewport);
    viewport.addEventListener("scroll", fitViewport);
    return () => {
      viewport.removeEventListener("resize", fitViewport);
      viewport.removeEventListener("scroll", fitViewport);
    };
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      const state = useStore.getState();
      if ((event.metaKey || event.ctrlKey) && !event.altKey) {
        const key = event.key.toLowerCase();
        if (key === "k") {
          event.preventDefault();
          useStore.setState((current) => ({ paletteOpen: !current.paletteOpen }));
          return;
        }
        if (!event.shiftKey && key === "f" && state.route.view === "thread" && !state.paletteOpen) {
          event.preventDefault();
          const selected = window.getSelection()?.toString().trim();
          actions.openFind(state.route.threadId, selected && selected.length <= 200 && !/[\r\n]/.test(selected) ? selected : undefined);
          return;
        }
        if (!event.shiftKey && key === "b") {
          event.preventDefault();
          actions.toggleSidebar();
          return;
        }
        if (!event.shiftKey && key === "n") {
          event.preventDefault();
          const summary = state.route.view === "thread" ? (state.threads[state.route.threadId] ?? state.open[state.route.threadId]?.summary) : undefined;
          const rawCwd = summary?.cwd?.trim() ? summary.cwd : null;
          const known = rawCwd ? state.projects.find((project) => samePath(project.path, rawCwd)) : undefined;
          const cwd =
            rawCwd && (!known || known.exists) && !isQuickChatPath(rawCwd, state.app?.dataDir) && !isScratchOrTempPath(rawCwd)
              ? (known?.path ?? rawCwd)
              : null;
          actions.navigate({ view: "new", projectPath: cwd, agentId: null });
          return;
        }
        if (event.shiftKey && state.route.view === "thread" && (key === "d" || key === "l")) {
          event.preventDefault();
          if (key === "d") actions.toggleChangesDrawer();
          else actions.toggleRawDrawer();
          return;
        }
        if (getDesktopChrome().chrome !== "web") {
          if (event.key === "=" || event.key === "+") {
            event.preventDefault();
            setUiZoom(usePrefs.getState().uiZoom + 0.1);
            return;
          }
          if (event.key === "-" || event.key === "_") {
            event.preventDefault();
            setUiZoom(usePrefs.getState().uiZoom - 0.1);
            return;
          }
          if (!event.shiftKey && event.key === "0") {
            event.preventDefault();
            setUiZoom(1);
            return;
          }
        }
        return;
      }
      if (event.altKey && !event.metaKey && !event.ctrlKey && !event.shiftKey && !overlayOpen() && !(event.target instanceof HTMLSelectElement)) {
        if (event.key === "ArrowUp" || event.key === "ArrowDown") {
          event.preventDefault();
          actions.cycleThread(event.key === "ArrowDown" ? 1 : -1);
          return;
        }
        const digit = /^Digit([1-9])$/.exec(event.code)?.[1];
        if (digit) {
          event.preventDefault();
          actions.jumpToActive(Number(digit) - 1);
          return;
        }
      }
      if (event.key === "Escape" && !event.defaultPrevented && state.rightDrawer && !state.paletteOpen && !state.mobileSidebarOpen && !overlayOpen()) {
        actions.closeDrawer();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const effectiveCollapsed = collapsed || previewCollapse;
  const sidebarWidth = dragWidth ?? savedWidth;
  const onSidebarPointerDown = (event: React.PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0 || collapsed) return;
    event.preventDefault();
    event.currentTarget.setPointerCapture(event.pointerId);
    dragRef.current = { x: event.clientX, width: sidebarWidth };
    setDragWidth(sidebarWidth);
    setPreviewCollapse(false);
  };
  const onSidebarPointerMove = (event: React.PointerEvent<HTMLDivElement>) => {
    const start = dragRef.current;
    if (!start) return;
    const raw = start.width + (event.clientX - start.x);
    if (raw < SIDEBAR_MIN - 48) {
      setPreviewCollapse(true);
    } else {
      setPreviewCollapse(false);
      setDragWidth(clampSidebarWidth(raw));
    }
  };
  const onSidebarPointerUp = (event: React.PointerEvent<HTMLDivElement>) => {
    if (!dragRef.current) return;
    dragRef.current = null;
    event.currentTarget.releasePointerCapture(event.pointerId);
    if (previewCollapse) {
      setPreviewCollapse(false);
      setDragWidth(null);
      setSidebarCollapsed(true);
      return;
    }
    if (dragWidth !== null) setSidebarWidth(dragWidth);
    setDragWidth(null);
  };

  return (
    <div
      ref={shellRef}
      className={cn(
        "relative top-[var(--verre-viewport-top,0px)] flex h-[calc(var(--verre-viewport-height,100dvh)-env(safe-area-inset-top))] min-h-0 w-full",
        dragWidth !== null && "select-none",
      )}
    >
      <aside
        data-app-sidebar
        data-collapsed={effectiveCollapsed || undefined}
        inert={effectiveCollapsed}
        style={effectiveCollapsed ? undefined : { width: sidebarWidth }}
        className={cn(
          "relative hidden h-full shrink-0 overflow-hidden border-sidebar-border bg-sidebar text-sidebar-foreground md:block",
          dragWidth === null && "transition-[width,border-color] duration-200 ease-out",
          effectiveCollapsed ? "w-0 border-r-0" : "border-r",
        )}
      >
        <div className="h-full" style={{ width: sidebarWidth }}>
          <SidebarContent />
        </div>
        {!collapsed ? (
          <div
            role="separator"
            aria-orientation="vertical"
            aria-label={t("drawer.resize")}
            onPointerDown={onSidebarPointerDown}
            onPointerMove={onSidebarPointerMove}
            onPointerUp={onSidebarPointerUp}
            onPointerCancel={onSidebarPointerUp}
            onDoubleClick={() => setSidebarWidth(SIDEBAR_DEFAULT)}
            className={cn(
              "absolute inset-y-0 -right-0.5 z-20 hidden w-1.5 cursor-col-resize transition-colors hover:bg-ring/40 md:block",
              dragWidth !== null && "bg-ring/50",
            )}
          />
        ) : null}
      </aside>
      <MobileSidebar />
      <main className="relative flex min-h-0 min-w-0 flex-1 flex-col bg-background">
        {route.view === "thread" ? (
          <ThreadView key={route.threadId} threadId={route.threadId} />
        ) : route.view === "new" ? (
          <NewThread projectPath={route.projectPath} agentId={route.agentId} />
        ) : route.view === "settings" ? (
          <SettingsView section={route.section} />
        ) : (
          <EmptyState />
        )}
      </main>
      <CommandPalette />
      <WindowControls />
      <ConnectionBanner />
      <Toasts />
      <DetachConfirm />
    </div>
  );
}
