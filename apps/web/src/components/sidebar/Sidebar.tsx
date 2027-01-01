import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ArrowUpCircleIcon,
  ChevronDownIcon,
  CircleAlertIcon,
  CodeIcon,
  CopyIcon,
  CornerDownRightIcon,
  ExternalLinkIcon,
  EyeIcon,
  EyeOffIcon,
  FolderIcon,
  FolderMinusIcon,
  FolderOpenIcon,
  FolderPlusIcon,
  FolderXIcon,
  GitBranchIcon,
  GitForkIcon,
  ListFilterIcon,
  LoaderCircleIcon,
  MessageCircleQuestionIcon,
  MoreHorizontalIcon,
  PanelLeftCloseIcon,
  PencilIcon,
  PinIcon,
  PinOffIcon,
  ScrollTextIcon,
  SearchIcon,
  SettingsIcon,
  SquarePenIcon,
  SquareTerminalIcon,
  XIcon,
} from "lucide-react";
import { createContext, memo, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import type { Project, ThreadSummary } from "~/api/types";
import { useT } from "~/i18n";
import { normalizePathKey as normalize, relativeTime, startTime, threadLabel } from "~/lib/format";
import { projectPlaces } from "~/lib/projects";
import { isQuickChatFolder, isScratchOrTempPath } from "~/lib/quickChats";
import { ariaShortcut, formatShortcut, useBinding } from "~/lib/keyboard";
import { getDesktopChrome } from "~/lib/desktopChrome";
import { cn, copyText, isMac } from "~/lib/utils";
import { RpcFailure } from "~/api/protocol";
import { type SidebarScope, setHideDisabledAgentHistory, setSidebarGroupOpen, setSidebarScope, THREAD_SOURCES, usePrefs } from "~/state/prefs";
import { actions, compareActive, hasUnseenFailure, hiddenProjectKeys, isActiveRootThread, isCatalogStub, needsThreadAttention, newDraftKey, threadAttention, useCanManageHost, useIsLocalDesktop, useRemoteDevice, useStore } from "~/state/store";
import { HostSwitcher, useHasHosts } from "../HostSwitcher";
import { errorMessage, toast } from "~/state/toast";
import { offeredUpdate, useUpdates } from "~/state/updates";
import { AgentIcon } from "../AgentIcon";
import { focusComposer, hasKeyboard } from "../chat/Composer";
import { UsageOverviewButton } from "../chat/RateLimits";
import { DeleteThreadDialog } from "../DeleteThreadDialog";
import { FolderBrowser } from "../FolderBrowser";
import { useNow } from "../hooks";
import { ProjectMonogram } from "../ProjectMonogram";
import { RenameDialog } from "../RenameDialog";
import { ThreadToolRequestMenuItems } from "../AutoAllow";
import { ThreadConnectionMenuItem, ThreadCopyMarkdownMenuItem, ThreadDeleteMenuItem, ThreadResumeMenuItem, ThreadUnreadMenuItem, toggleThreadArchive } from "../ThreadMenuActions";
import { Button } from "../ui/button";
import {
  ContextMenu,
  Dialog,
  DialogDescription,
  DialogFooter,
  DialogPopup,
  DialogTitle,
  Menu,
  MenuCheckboxItem,
  MenuGroupLabel,
  MenuItem,
  MenuPopup,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
  Tip,
} from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { useHeaderChromeClass, useSidebarBrand, useWindowDragProps } from "../WindowChrome";
import { VerreMark } from "../VerreMark";

const PAGE = 5;

/** Opens the new thread page ready to type in, also when it is already the page shown. */
function startThread(projectPath: string | null) {
  actions.navigate({ view: "new", projectPath, agentId: null });
  if (hasKeyboard()) focusComposer(newDraftKey(projectPath));
}

const QUICK_KEY = "\u0000quick";

const rowBase =
  "group/sidebar-row relative flex w-full cursor-pointer select-none items-center gap-2.5 overflow-hidden rounded-md text-left outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring";

const ATTENTION = {
  running: { Icon: LoaderCircleIcon, className: "text-info-foreground", spin: true, label: "status.running" },
  input: { Icon: MessageCircleQuestionIcon, className: "text-warning-foreground", spin: false, label: "status.awaiting_input" },
  error: { Icon: CircleAlertIcon, className: "text-error-foreground", spin: false, label: "status.error" },
} as const;

/** The word appears only when the row has room to spare, so a status never squeezes the title. */
function StatusLabel({ thread, iconOnly }: { thread: ThreadSummary; iconOnly?: boolean }) {
  const t = useT();
  const attention = threadAttention(thread);
  if (!attention) return null;
  const status = ATTENTION[attention];
  const label = t(status.label);
  return (
    <span className={cn("inline-flex items-center gap-1 text-xs font-medium", status.className)} title={label}>
      <status.Icon className={cn("size-3.5", status.spin && "animate-spin")} aria-label={label} />
      {iconOnly ? null : (
        <span aria-hidden className="hidden @min-[20rem]:inline">
          {label}
        </span>
      )}
    </span>
  );
}

const ROW_HEIGHT = { hint: 56, project: 40, thread: 36, more: 29, empty: 29, loadall: 37, section: 40, heading: 32, subgroup: 30 } as const;

type Heading = "active" | "pinned" | "quick" | "projects";

type SidebarRow =
  | { kind: "project"; key: string; project: Pick<Project, "path" | "name" | "exists" | "pinned" | "hidden">; suffix?: string; count: number; archivable: number; nothingToArchive: boolean; collapsed: boolean; attention: string | null }
  | { kind: "thread"; key: string; thread: ThreadSummary; inProject: boolean; context?: string; branch?: string; childrenOpen?: boolean; parentId?: string; slot?: number; echo?: boolean; inPinned?: boolean }
  | { kind: "more"; key: string; path: string; hidden: number; remote: number; expanded: boolean; flat?: boolean }
  | { kind: "hint"; key: string; text: string; action: string; onAction: () => void }
  | { kind: "section"; key: string; group: SectionGroup; count: number; open: boolean }
  | { kind: "subgroup"; key: string; group: string; count: number; open: boolean }
  | { kind: "heading"; key: string; heading: Heading; count: number }
  | { kind: "loadall"; key: string }
  | { kind: "empty"; key: string; text: string; inProject?: boolean; nested?: boolean };

type SectionGroup = "older" | "missing" | "archived";

const DAY = 86_400_000;

function basename(path: string | null) {
  return (path ?? "").split(/[\\/]/).filter(Boolean).at(-1) ?? "";
}

/** How long the pointer rests before the rows move again. */
const AIM_MS = 1500;

/** The Active group and the order of everything as they were when the pointer began to move over
 * the list. Rows stay where they are while the user aims at one, whatever the agents do meanwhile. */
type Frozen = { active: string[]; at: Map<string, number> };

/** Keeps the row the reader just opened where it was in the Active group, although opening it
 * cleared what put it there: otherwise the next row jumps under the pointer. */
function holdSlot(list: ThreadSummary[], held: { thread: ThreadSummary; slot: number } | null) {
  if (!held || list.some((thread) => thread.id === held.thread.id)) return list;
  return [...list.slice(0, held.slot), held.thread, ...list.slice(held.slot)];
}

const RenameContext = createContext<(thread: ThreadSummary) => void>(() => undefined);
const DeleteContext = createContext<(thread: ThreadSummary) => void>(() => undefined);

/** Only a browser has tabs to put a second thread in. */
const opensTabs = () => getDesktopChrome().chrome === "web";

function copy(text: string, t: ReturnType<typeof useT>) {
  void copyText(text).then((ok) => (ok ? toast.success(t("common.copied")) : undefined));
}

function ThreadMenuItems({ thread }: { thread: ThreadSummary }) {
  const t = useT();
  const local = useIsLocalDesktop();
  const rename = useContext(RenameContext);
  const remove = useContext(DeleteContext);
  const cwd = thread.cwd?.trim() ? thread.cwd : null;
  const failureId = hasUnseenFailure(thread) ? thread.unseenFailureId : null;
  return (
    <>
      {failureId ? (
        <MenuItem onClick={() => void actions.acknowledgeFailure(thread.id, failureId)}>
          <EyeIcon />
          {t("thread.acknowledgeFailure")}
        </MenuItem>
      ) : null}
      {opensTabs() && hasKeyboard() ? (
        <MenuItem onClick={() => actions.openThreadTab(thread.id)}>
          <ExternalLinkIcon />
          {t("thread.openTab")}
        </MenuItem>
      ) : null}
      <MenuItem onClick={() => rename(thread)}>
        <PencilIcon />
        {t("thread.rename")}
      </MenuItem>
      <MenuItem onClick={() => void actions.updateThread(thread.id, { pinned: !thread.pinned })}>
        {thread.pinned ? <PinOffIcon /> : <PinIcon />}
        {thread.pinned ? t("thread.unpin") : t("thread.pin")}
      </MenuItem>
      <ThreadUnreadMenuItem thread={thread} />
      <MenuItem onClick={() => toggleThreadArchive(thread, t)}>
        {thread.archived ? <ArchiveRestoreIcon /> : <ArchiveIcon />}
        {thread.archived ? t("thread.unarchive") : t("thread.archive")}
      </MenuItem>
      {cwd && local ? (
        <>
          <MenuSeparator />
          <MenuItem onClick={() => void actions.openExternal(cwd, "folder")}>
            <FolderOpenIcon />
            {t("open.folder")}
          </MenuItem>
          <ThreadResumeMenuItem thread={thread} cwd={cwd} />
        </>
      ) : null}
      <MenuSeparator />
      <ThreadCopyMarkdownMenuItem thread={thread} />
      <MenuItem onClick={() => copy(thread.nativeId, t)}>
        <CopyIcon />
        {t("thread.copyId")}
      </MenuItem>
      {!local ? <ThreadResumeMenuItem thread={thread} cwd={cwd} /> : null}
      {cwd ? (
        <MenuItem onClick={() => copy(cwd, t)}>
          <CopyIcon />
          {t("open.copyPath")}
        </MenuItem>
      ) : null}
      <MenuItem
        onClick={() => {
          actions.navigate({ view: "thread", threadId: thread.id });
          actions.openRawDrawer();
        }}
      >
        <ScrollTextIcon />
        {t("thread.rawLog")}
      </MenuItem>
      <ThreadToolRequestMenuItems thread={thread} />
      <ThreadConnectionMenuItem thread={thread} />
      <ThreadDeleteMenuItem thread={thread} onDelete={remove} />
    </>
  );
}

const ThreadRow = memo(function ThreadRow({
  thread,
  active,
  now,
  inProject,
  context,
  branch,
  childrenOpen,
  onToggleChildren,
  parentId,
  slot,
  onHold,
  inPinned,
}: {
  thread: ThreadSummary;
  active: boolean;
  /** Place in the Active group, which the row keeps while its thread is open. */
  slot?: number;
  onHold?: (held: { id: string; slot: number }) => void;
  /** Under the Pinned heading the pin mark would only repeat it. */
  inPinned?: boolean;
  now: number;
  inProject: boolean;
  /** Project named beside the title. */
  context?: string;
  /** Branch of the worktree the thread runs in. */
  branch?: string;
  childrenOpen?: boolean;
  onToggleChildren?: (threadId: string) => void;
  /** Set for a linked child listed under its parent: opening it shows the parent with the child in the drawer. */
  parentId?: string;
}) {
  const t = useT();
  const busy = needsThreadAttention(thread);
  const unread = useStore((s) => !!s.unreadCompleted[thread.id]);
  const attaching = useStore((s) => !!s.attaching[thread.id]);
  // Whoever shows automated sessions is looking for linked ones too.
  const showChildCount = useStore((s) => s.filters.showInternal);
  const label = threadLabel(thread);
  const forkSource = useStore((s) => {
    const fork = thread.forkedFrom;
    const source = fork && s.threads[fork.threadId];
    return source ? threadLabel(source) : fork?.title;
  });
  const forked = forkSource === undefined ? null : t("thread.forkedFrom", { title: forkSource });
  const toggle = (event: React.SyntheticEvent) => {
    event.preventDefault();
    event.stopPropagation();
    onToggleChildren?.(thread.id);
  };
  const button = (
    <ContextMenu content={() => <ThreadMenuItems thread={thread} />}>
      <button
        type="button"
        aria-current={active ? "page" : undefined}
        onClick={(event) => {
          if ((isMac ? event.metaKey : event.ctrlKey) && opensTabs()) {
            actions.openThreadTab(thread.id);
            return;
          }
          if (slot !== undefined) onHold?.({ id: thread.id, slot });
          if (!parentId) {
            actions.navigate({ view: "thread", threadId: thread.id });
            return;
          }
          actions.navigate({ view: "thread", threadId: parentId });
          actions.openChildDrawer(thread.id, parentId);
        }}
        title={[label, forked, branch, (!inProject || branch) && thread.cwd, thread.updatedAt && startTime(thread.updatedAt)].filter(Boolean).join(" · ")}
        className={cn(
          rowBase,
          "@container h-[34px] rounded-[7px]",
          inProject || parentId ? "gap-2" : "gap-2.5",
          inProject ? (parentId ? "ps-4 pe-2" : "px-2") : parentId ? "ps-4 pe-2" : "ps-2.5 pe-2",
          active
            ? "bg-sidebar-row-active text-sidebar-foreground not-focus-visible:ring-1 not-focus-visible:ring-inset dark:not-focus-visible:ring-sidebar-foreground/6 light:not-focus-visible:ring-sidebar-border/85 light:shadow-[0_1px_2px_rgba(0,0,0,0.04)]"
            : "text-sidebar-foreground hover:bg-sidebar-row-hover data-popup-open:bg-sidebar-row-hover",
        )}
      >
        {parentId ? <CornerDownRightIcon className="size-3 shrink-0 text-sidebar-muted-foreground/60" /> : null}
        <span
          className={cn(
            "flex shrink-0 items-center transition-opacity",
            !active && !busy && !unread && "opacity-75 group-focus-within/sidebar-row:opacity-100 group-hover/sidebar-row:opacity-100",
          )}
        >
          <AgentIcon agentId={thread.agentId} className="size-4" />
        </span>
        <span
          className={cn(
            "min-w-0 flex-1 truncate text-start text-sm",
            active || busy || unread ? "font-medium text-sidebar-foreground" : "text-sidebar-foreground/80 group-hover/sidebar-row:text-sidebar-foreground",
            thread.archived && "italic",
          )}
        >
          {label}
        </span>
        {context ? <span className="max-w-[35%] shrink truncate text-xs text-sidebar-muted-foreground/75">{context}</span> : null}
        {/* What tells the row apart is in its title; the marks say what it is and the tooltip names them. */}
        {forked ? <GitForkIcon className="size-3 shrink-0 text-sidebar-muted-foreground/80" aria-label={forked} /> : null}
        {branch ? <GitBranchIcon className="size-3 shrink-0 text-sidebar-muted-foreground/80" aria-label={branch} /> : null}
        {thread.pinned && !inPinned ? <PinIcon className="size-3 shrink-0 text-sidebar-muted-foreground/80" aria-label={t("thread.pinned")} /> : null}
        {thread.childCount > 0 && onToggleChildren ? (
          <span
            role="button"
            tabIndex={0}
            aria-expanded={!!childrenOpen}
            aria-label={childrenOpen ? t("sidebar.hideChildren") : t("sidebar.showChildren")}
            title={`${t("sidebar.children", { n: thread.childCount })} · ${childrenOpen ? t("sidebar.hideChildren") : t("sidebar.showChildren")}`}
            onClick={toggle}
            onKeyDown={(event) => (event.key === "Enter" || event.key === " ") && toggle(event)}
            className={cn(
              "inline-flex h-5 shrink-0 items-center gap-0.5 rounded px-1 text-[11px] tabular-nums text-sidebar-muted-foreground outline-none transition-opacity hover:bg-sidebar-row-active hover:text-sidebar-foreground focus-visible:opacity-100 focus-visible:ring-1 focus-visible:ring-ring",
              !childrenOpen && !showChildCount && "hidden group-focus-within/sidebar-row:inline-flex group-hover/sidebar-row:inline-flex pointer-coarse:inline-flex",
            )}
          >
            <ChevronDownIcon className={cn("size-3 transition-transform", !childrenOpen && "-rotate-90")} />
            {thread.childCount}
          </span>
        ) : thread.childCount > 0 ? (
          <span
            className="inline-flex shrink-0 items-center gap-0.5 text-[11px] tabular-nums text-sidebar-muted-foreground"
            title={t("sidebar.children", { n: thread.childCount })}
          >
            <CornerDownRightIcon className="size-3" />
            {thread.childCount}
          </span>
        ) : null}
        <span className="ml-auto flex h-6 shrink-0 items-center justify-end gap-1.5 text-[11px] tabular-nums text-sidebar-muted-foreground/72">
          {attaching ? (
            <Spinner className="size-3.5 text-muted-foreground" aria-label={t("thread.attaching")} />
          ) : busy ? (
            <StatusLabel thread={thread} iconOnly={!!context} />
          ) : (
            <>
              {!parentId ? (
                <span
                  role="button"
                  tabIndex={0}
                  aria-label={thread.archived ? t("thread.unarchive") : t("thread.archive")}
                  title={thread.archived ? t("thread.unarchive") : t("thread.archive")}
                  onClick={(event) => {
                    event.preventDefault();
                    event.stopPropagation();
                    toggleThreadArchive(thread, t);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" || event.key === " ") {
                      event.preventDefault();
                      event.stopPropagation();
                      toggleThreadArchive(thread, t);
                    }
                  }}
                  className={cn(
                    "hidden size-5 items-center justify-center rounded text-sidebar-muted-foreground outline-none hover:text-sidebar-foreground focus-visible:ring-1 focus-visible:ring-ring group-focus-within/sidebar-row:inline-flex group-hover/sidebar-row:inline-flex",
                    active ? "hover:bg-sidebar-row-hover" : "hover:bg-sidebar-row-active",
                  )}
                >
                  {thread.archived ? <ArchiveRestoreIcon className="size-3.5" /> : <ArchiveIcon className="size-3.5" />}
                </span>
              ) : null}
              {unread ? <span className="size-1.5 rounded-full bg-info" aria-label={t("sidebar.unread")} /> : null}
              <span className={cn(!parentId && "group-focus-within/sidebar-row:hidden group-hover/sidebar-row:hidden")}>
                {relativeTime(thread.updatedAt, t, now)}
              </span>
            </>
          )}
        </span>
      </button>
    </ContextMenu>
  );
  if (inProject) return button;
  return <div className="flex h-full items-center">{button}</div>;
});

function ProjectMenuItems({ project, onArchive, onRemove }: { project: Pick<Project, "path" | "name" | "exists" | "pinned" | "hidden">; onArchive: () => void; onRemove: () => void }) {
  const t = useT();
  const local = useIsLocalDesktop();
  return (
    <>
      {project.exists ? (
        <MenuItem onClick={() => startThread(project.path)}>
          <SquarePenIcon />
          {t("sidebar.newThread")}
        </MenuItem>
      ) : null}
      <MenuItem onClick={() => void actions.updateProject(project.path, { pinned: !project.pinned })}>
        {project.pinned ? <PinOffIcon /> : <PinIcon />}
        {project.pinned ? t("sidebar.unpin") : t("sidebar.pin")}
      </MenuItem>
      <MenuItem onClick={() => void actions.updateProject(project.path, { hidden: !project.hidden })}>
        {project.hidden ? <EyeIcon /> : <EyeOffIcon />}
        {project.hidden ? t("sidebar.unhide") : t("sidebar.hide")}
      </MenuItem>
      <MenuItem onClick={onArchive}>
        <ArchiveIcon />
        {t("sidebar.archiveProjectThreads")}
      </MenuItem>
      {local && project.exists ? (
        <>
          <MenuSeparator />
          <MenuItem onClick={() => void actions.openExternal(project.path, "folder")}>
            <FolderOpenIcon />
            {t("open.folder")}
          </MenuItem>
          <MenuItem onClick={() => void actions.openExternal(project.path, "terminal")}>
            <SquareTerminalIcon />
            {t("open.terminal")}
          </MenuItem>
          <MenuItem onClick={() => void actions.openExternal(project.path, "editor")}>
            <CodeIcon />
            {t("open.editor")}
          </MenuItem>
        </>
      ) : null}
      <MenuSeparator />
      <MenuItem onClick={() => copy(project.path, t)}>
        <CopyIcon />
        {t("open.copyPath")}
      </MenuItem>
      <MenuItem destructive onClick={onRemove}>
        <FolderMinusIcon />
        {t("sidebar.remove")}
      </MenuItem>
    </>
  );
}

const ProjectHeader = memo(function ProjectHeader({ row }: { row: Extract<SidebarRow, { kind: "project" }> }) {
  const t = useT();
  const { project, collapsed, count, archivable, nothingToArchive, attention, suffix } = row;
  const [refusal, setRefusal] = useState<string | null>(null);
  const [archiveOpen, setArchiveOpen] = useState(false);
  const [archiving, setArchiving] = useState(false);
  const archive = async (threadIds?: string[]) => {
    if (archiving) return;
    setArchiving(true);
    try {
      const result = await actions.archiveProjectThreads(project.path, threadIds);
      const archivedCount = result.archivedCount;
      const archivedThreadIds = result.archivedThreadIds ?? [];
      const failed = Object.keys(result.failures ?? {});
      if (failed.length) {
        toast.error(t("sidebar.archiveFailed", { count: failed.length }) + " " + result.failures[failed[0]!]!, {
          label: t("common.retry"),
          onClick: () => void archive(failed),
        });
      }
      if (archivedCount === 0 && !failed.length) {
        toast.info(t("sidebar.archiveProjectEmpty"));
      } else if (archivedCount) {
        toast.success(
          t("sidebar.archiveProjectDone", { count: archivedCount }),
          archivedThreadIds.length > 0
            ? {
                label: t("common.undo"),
                onClick: () =>
                  void actions.setThreadsArchived(archivedThreadIds, false).then(({ failed: undoFailed, firstError }) => {
                    if (undoFailed.length && firstError) toast.error(firstError);
                  }),
              }
            : undefined,
        );
      }
      setArchiveOpen(false);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setArchiving(false);
    }
  };
  const real = project.path !== "";
  const askArchive = () => (nothingToArchive ? toast.info(t("sidebar.archiveProjectEmpty")) : setArchiveOpen(true));
  const remove = () =>
    actions
      .removeProject(project.path)
      .then((removed) => (removed ? toast.success(t("sidebar.removed", { name: project.name })) : setRefusal(t("sidebar.removeKept"))))
      .catch((error: unknown) => {
        if (error instanceof RpcFailure && error.code === "bad_request")
          setRefusal(/sessions still point at this folder/i.test(error.message) ? t("sidebar.removeKept") : error.message);
        else if (error instanceof RpcFailure && /unknown rpc method/i.test(error.message)) setRefusal(t("sidebar.removeUnsupported"));
        else toast.error(errorMessage(error));
      });
  return (
    <div className="group/project-folder relative pt-2">
      <ContextMenu disabled={!real} content={() => <ProjectMenuItems project={project} onArchive={askArchive} onRemove={() => void remove()} />}>
        <button
          type="button"
          aria-expanded={!collapsed}
          onClick={() => actions.toggleProject(project.path, collapsed)}
          title={project.path || undefined}
          className="flex h-8 w-full cursor-pointer items-center gap-2.5 rounded-(--control-radius) ps-(--sidebar-row-content-inset) pe-2 text-left outline-none hover:bg-sidebar-row-hover focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring data-popup-open:bg-sidebar-row-hover"
        >
          {project.exists && real ? (
            <ProjectMonogram name={project.name} place={suffix} className={cn("size-4 shrink-0", project.hidden && "opacity-55")} />
          ) : project.exists ? (
            <FolderIcon className="size-4 shrink-0 text-sidebar-muted-foreground" />
          ) : (
            <FolderXIcon className="size-4 shrink-0 text-sidebar-muted-foreground/70" />
          )}
          <span
            className={cn(
              "min-w-0 flex-1 truncate text-sm font-medium text-sidebar-foreground/92",
              (!project.exists || project.hidden) && "text-sidebar-muted-foreground",
              real &&
                (project.exists
                  ? "group-hover/project-folder:pe-13 group-focus-within/project-folder:pe-13 group-has-[[data-popup-open]]/project-folder:pe-13"
                  : "group-hover/project-folder:pe-7 group-focus-within/project-folder:pe-7 group-has-[[data-popup-open]]/project-folder:pe-7"),
              real && !attention && "pointer-coarse:pe-8",
            )}
          >
            {project.name}
            {suffix ? <span className="ms-1.5 font-normal text-xs text-sidebar-muted-foreground/72">{suffix}</span> : null}
          </span>
          {project.pinned ? (
            <PinIcon
              className={cn(
                "size-3 shrink-0 text-sidebar-muted-foreground/70",
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:hidden",
              )}
            />
          ) : null}
          {attention ? (
            <span
              className={cn(
                "size-1.5 shrink-0 rounded-full",
                attention,
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:me-8",
              )}
            />
          ) : null}
          {collapsed && count > 0 ? (
            <span
              className={cn(
                "shrink-0 text-[11px] tabular-nums text-sidebar-muted-foreground/72",
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:hidden",
              )}
            >
              {count}
            </span>
          ) : null}
          <ChevronDownIcon className={cn("size-3 shrink-0 text-sidebar-muted-foreground/75 transition-transform", collapsed && "-rotate-90")} />
        </button>
      </ContextMenu>
      {real ? (
        <span className="absolute top-2 right-6 flex h-8 items-center gap-0.5 opacity-0 focus-within:opacity-100 group-hover/project-folder:opacity-100 group-has-[[data-popup-open]]/project-folder:opacity-100 pointer-coarse:opacity-100">
          <Menu>
            <MenuTrigger
              render={
                <Button
                  size="icon-xs"
                  variant="ghost-muted"
                  aria-label={t("thread.more")}
                  className="pointer-coarse:after:min-h-8 pointer-coarse:after:min-w-8"
                />
              }
            >
              <MoreHorizontalIcon />
            </MenuTrigger>
            <MenuPopup align="end">
              <ProjectMenuItems project={project} onArchive={askArchive} onRemove={() => void remove()} />
            </MenuPopup>
          </Menu>
          {project.exists ? (
            <Tip label={t("sidebar.newThreadIn", { name: project.name })}>
              <Button
                size="icon-xs"
                variant="ghost-muted"
                aria-label={t("sidebar.newThreadIn", { name: project.name })}
                className="pointer-coarse:hidden"
                onClick={() => startThread(project.path)}
              >
                <SquarePenIcon />
              </Button>
            </Tip>
          ) : null}
        </span>
      ) : null}
      <Dialog open={archiveOpen} onOpenChange={(open) => !archiving && setArchiveOpen(open)}>
        <DialogPopup className="max-w-md">
          <div className="flex flex-col gap-4 p-5">
            <div className="flex flex-col gap-1 pe-8">
              <DialogTitle>{t("sidebar.archiveProjectTitle", { name: project.name })}</DialogTitle>
              <DialogDescription>
                {archivable > 0
                  ? `${t("sidebar.archiveProjectCount", { count: archivable })} ${t("sidebar.archiveProjectDescription")}`
                  : t("sidebar.archiveProjectDescription")}
              </DialogDescription>
            </div>
            <DialogFooter>
              <Button variant="ghost" disabled={archiving} onClick={() => setArchiveOpen(false)}>
                {t("common.cancel")}
              </Button>
              <Button disabled={archiving} onClick={() => void archive()}>
                <ArchiveIcon />
                {t("thread.archive")}
              </Button>
            </DialogFooter>
          </div>
        </DialogPopup>
      </Dialog>
      <Dialog open={refusal !== null} onOpenChange={(open) => !open && setRefusal(null)}>
        <DialogPopup className="max-w-md">
          <div className="flex flex-col gap-4 p-5">
            <div className="flex flex-col gap-1 pe-8">
              <DialogTitle>{t("sidebar.removeRefusedTitle", { name: project.name })}</DialogTitle>
              <DialogDescription>{refusal}</DialogDescription>
            </div>
            <DialogFooter>
              <Button variant="ghost" onClick={() => setRefusal(null)}>
                {t("common.cancel")}
              </Button>
              <Button
                onClick={() => {
                  setRefusal(null);
                  void actions.updateProject(project.path, { hidden: true });
                }}
              >
                <EyeOffIcon />
                {t("sidebar.hide")}
              </Button>
            </DialogFooter>
          </div>
        </DialogPopup>
      </Dialog>
    </div>
  );
});

function HeadingRow({ row }: { row: Extract<SidebarRow, { kind: "heading" }> }) {
  const t = useT();
  const label =
    row.heading === "active"
      ? t("sidebar.active")
      : row.heading === "pinned"
        ? t("thread.pinned")
        : row.heading === "quick"
          ? t("sidebar.quickChats")
          : t("sidebar.projects");
  return (
    <div className="flex h-full items-end gap-2 px-(--sidebar-row-content-inset) pb-1 text-xs font-medium text-sidebar-muted-foreground/85">
      <span className="min-w-0 flex-1 truncate">{label}</span>
      {row.heading !== "projects" && row.heading !== "quick" && row.count > 0 ? <span className="text-[11px] tabular-nums text-sidebar-muted-foreground/72">{row.count}</span> : null}
      {row.heading === "quick" ? (
        <span className="-me-2 -mb-0.5 flex items-center gap-1">
          {row.count > 0 ? <span className="text-[11px] tabular-nums text-sidebar-muted-foreground/72">{row.count}</span> : null}
          <Tip label={t("sidebar.newThreadIn", { name: t("sidebar.quickChats") })}>
            <Button
              size="icon-xs"
              variant="ghost-muted"
              aria-label={t("sidebar.newThreadIn", { name: t("sidebar.quickChats") })}
              onClick={() => startThread(null)}
            >
              <SquarePenIcon />
            </Button>
          </Tip>
        </span>
      ) : null}
      {row.heading === "projects" ? (
        <span className="-me-2 -mb-0.5 flex items-center gap-0.5">
          <FilterMenu />
          <AddProjectButton />
        </span>
      ) : null}
    </div>
  );
}

function AddProjectButton() {
  const t = useT();
  const local = useCanManageHost();
  const [open, setOpen] = useState(false);
  if (!local) return null;
  return (
    <>
      <Tip label={t("sidebar.addProject")}>
        <Button size="icon-xs" variant="ghost-muted" aria-label={t("sidebar.addProject")} onClick={() => setOpen(true)}>
          <FolderPlusIcon />
        </Button>
      </Tip>
      <FolderBrowser
        open={open}
        onOpenChange={setOpen}
        onChoose={(path) => {
          setOpen(false);
          actions
            .addProject(path)
            .then((project) => {
              actions.toggleProject(project.path, true);
              startThread(project.path);
            })
            .catch((error: unknown) => toast.error(errorMessage(error)));
        }}
      />
    </>
  );
}

function SubgroupRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "subgroup" }>; onToggle: (group: string, open: boolean) => void }) {
  const t = useT();
  return (
    <button
      type="button"
      aria-expanded={row.open}
      onClick={() => onToggle(row.group, !row.open)}
      className="flex h-7 w-full cursor-pointer items-center gap-2 rounded-md px-2 text-left text-xs text-sidebar-muted-foreground/85 outline-none hover:bg-sidebar-row-hover hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
    >
      <span className="flex size-4 shrink-0 items-center justify-center">
        <ChevronDownIcon className={cn("size-3 shrink-0 text-sidebar-muted-foreground/75 transition-transform", !row.open && "-rotate-90")} />
      </span>
      <span className="min-w-0 flex-1 truncate">{t("sidebar.automated", { n: row.count })}</span>
    </button>
  );
}

/** Rows that belong visually inside an expanded project and share its vertical guide rail. */
function isProjectRow(row: SidebarRow | undefined): boolean {
  if (!row) return false;
  if (row.kind === "thread") return row.inProject;
  if (row.kind === "more") return !row.flat;
  if (row.kind === "subgroup") return true;
  if (row.kind === "empty") return !!row.inProject;
  return false;
}

/** The sidebar can hold hundreds of projects and threads; only the rows near the viewport are
 * rendered. Every row kind has a fixed height, so offsets are exact. */
function VirtualRows({
  rows,
  activeId,
  now,
  onToggleMore,
  onToggleSection,
  onToggleGroup,
  onToggleChildren,
  onHold,
  onAim,
  onLeave,
}: {
  rows: SidebarRow[];
  activeId: string | null;
  now: number;
  onToggleMore: (path: string) => void;
  onToggleSection: (group: SectionGroup, open: boolean) => void;
  onToggleGroup: (group: string, open: boolean) => void;
  onToggleChildren: (threadId: string) => void;
  onHold: (held: { id: string; slot: number }) => void;
  onAim: () => void;
  onLeave: () => void;
}) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const [view, setView] = useState({ top: 0, height: 800 });
  const offsets = useMemo(() => {
    const list = [0];
    for (const row of rows) list.push(list.at(-1)! + rowHeight(row));
    return list;
  }, [rows]);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const update = () => setView({ top: scroller.scrollTop, height: scroller.clientHeight });
    const observer = new ResizeObserver(update);
    observer.observe(scroller);
    update();
    return () => observer.disconnect();
  }, []);

  const overscan = 600;
  const start = Math.max(0, upperBound(offsets, view.top - overscan) - 1);
  const end = Math.min(rows.length, upperBound(offsets, view.top + view.height + overscan));
  return (
    <div
      ref={scrollerRef}
      onScroll={(event) => setView({ top: event.currentTarget.scrollTop, height: event.currentTarget.clientHeight })}
      onPointerMove={(event) => event.pointerType === "mouse" && onAim()}
      onPointerLeave={onLeave}
      className="min-h-0 flex-1 overflow-y-auto px-2 pb-2 [scrollbar-gutter:stable]"
    >
      <div style={{ height: offsets.at(-1), position: "relative" }}>
        <div style={{ transform: `translateY(${offsets[start]}px)` }}>
          {rows.slice(start, end).map((row, offset) => {
            const index = start + offset;
            const inProject = isProjectRow(row);
            const first = inProject && !isProjectRow(rows[index - 1]);
            const last = inProject && !isProjectRow(rows[index + 1]);
            const content =
              row.kind === "project" ? (
                <ProjectHeader row={row} />
              ) : row.kind === "thread" ? (
                <ThreadRow
                  thread={row.thread}
                  active={row.thread.id === activeId && !row.echo}
                  slot={row.slot}
                  inPinned={row.inPinned}
                  onHold={onHold}
                  now={now}
                  inProject={row.inProject}
                  context={row.context}
                  branch={row.branch}
                  childrenOpen={row.childrenOpen}
                  onToggleChildren={row.parentId ? undefined : onToggleChildren}
                  parentId={row.parentId}
                />
              ) : row.kind === "more" ? (
                <MoreRow row={row} onToggle={onToggleMore} />
              ) : row.kind === "hint" ? (
                <HintRow row={row} />
              ) : row.kind === "section" ? (
                <SectionRow row={row} onToggle={onToggleSection} />
              ) : row.kind === "subgroup" ? (
                <SubgroupRow row={row} onToggle={onToggleGroup} />
              ) : row.kind === "heading" ? (
                <HeadingRow row={row} />
              ) : row.kind === "loadall" ? (
                <LoadAllRow />
              ) : row.inProject ? (
                <div className={cn("flex h-full items-center text-xs text-sidebar-muted-foreground", row.nested ? "ps-6" : "ps-2")}>{row.text}</div>
              ) : (
                <div className={cn("flex h-full items-center text-xs text-sidebar-muted-foreground", row.nested ? "ps-10" : "ps-2.5")}>{row.text}</div>
              );
            return (
              <div key={row.key} style={{ height: rowHeight(row) }}>
                {inProject ? (
                  <div className="relative flex h-full items-center ps-6">
                    <span
                      aria-hidden
                      className={cn(
                        "pointer-events-none absolute start-[17.5px] w-px bg-sidebar-foreground/9 dark:bg-sidebar-foreground/10",
                        first ? "top-[3px] rounded-t-full" : "top-0",
                        last ? "bottom-1 rounded-b-full" : "bottom-0",
                      )}
                    />
                    <div className="min-w-0 flex-1">{content}</div>
                  </div>
                ) : (
                  content
                )}
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

function HintRow({ row }: { row: Extract<SidebarRow, { kind: "hint" }> }) {
  return (
    <div className="flex h-full flex-col justify-center ps-3 pe-2 text-xs text-sidebar-muted-foreground">
      <p className="line-clamp-2">{row.text}</p>
      <button type="button" onClick={row.onAction} className="w-fit cursor-pointer rounded-sm font-medium text-primary hover:underline focus-visible:ring-2 focus-visible:ring-ring">
        {row.action}
      </button>
    </div>
  );
}

function LoadAllRow() {
  const t = useT();
  const loading = useStore((s) => s.loadingMore);
  return (
    <button
      type="button"
      disabled={loading}
      onClick={() => void actions.loadMoreThreads()}
      className="mt-2 h-8 w-full rounded-md px-(--sidebar-row-content-inset) text-left text-xs text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground disabled:opacity-60"
    >
      {loading ? t("common.loading") : t("sidebar.loadOlder")}
    </button>
  );
}

function MoreRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "more" }>; onToggle: (path: string) => void }) {
  const t = useT();
  const button = (
    <button
      type="button"
      onClick={() => {
        if (!row.expanded && row.hidden > 0) onToggle(row.path);
        else if (row.remote > 0) {
          if (!row.expanded) onToggle(row.path);
          void actions.loadProjectThreads(row.path);
        } else onToggle(row.path);
      }}
      className={cn(
        "h-7 w-full cursor-pointer rounded-md text-left text-xs text-sidebar-muted-foreground/85 hover:bg-sidebar-row-hover hover:text-sidebar-foreground",
        row.flat ? "px-2.5" : "px-2",
      )}
    >
      {!row.expanded && row.hidden > 0
        ? t("sidebar.showMore", { n: row.hidden + row.remote })
        : row.remote > 0
          ? t("sidebar.loadMore", { n: row.remote })
          : t("sidebar.showLess")}
    </button>
  );
  if (!row.flat) return button;
  return <div className="flex h-full items-center">{button}</div>;
}

function SectionRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "section" }>; onToggle: (group: SectionGroup, open: boolean) => void }) {
  const t = useT();
  const title =
    row.group === "older"
      ? t("sidebar.olderProjects", { n: row.count })
      : row.group === "archived"
        ? `${t("sidebar.archived")} (${row.count})`
        : t("sidebar.missingFolders", { n: row.count });
  return (
    <div className="pt-2">
      <button
        type="button"
        aria-expanded={row.open}
        onClick={() => onToggle(row.group, !row.open)}
        className="flex h-8 w-full cursor-pointer items-center gap-2.5 rounded-(--control-radius) ps-(--sidebar-row-content-inset) pe-2 text-left text-xs font-medium text-sidebar-muted-foreground outline-none hover:bg-sidebar-row-hover hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
      >
        <span className="flex size-4 shrink-0 items-center justify-center">
          <ChevronDownIcon className={cn("size-3 shrink-0 text-sidebar-muted-foreground/75 transition-transform", !row.open && "-rotate-90")} />
        </span>
        <span className="min-w-0 flex-1 truncate">{title}</span>
      </button>
    </div>
  );
}

function rowHeight(row: SidebarRow) {
  return ROW_HEIGHT[row.kind];
}

function upperBound(offsets: number[], value: number) {
  let low = 0;
  let high = offsets.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (offsets[middle]! <= value) low = middle + 1;
    else high = middle;
  }
  return low;
}

function FilterMenu() {
  const t = useT();
  const filters = useStore((s) => s.filters);
  const agents = useStore((s) => s.agents);
  const settings = useStore((s) => s.settings);
  const threads = useStore((s) => s.threads);
  const scope = usePrefs((s) => s.sidebarScope);
  const hiddenCount = useStore((s) => s.projects.filter((p) => p.hidden).length);
  const threadAgents = useMemo(() => new Set(Object.values(threads).map((thread) => thread.agentId)), [threads]);
  const visibleAgents = useMemo(
    () =>
      agents.filter(
        (agent) =>
          filters.agentIds.includes(agent.id) ||
          threadAgents.has(agent.id) ||
          (settings?.agents[agent.id]?.enabled !== false && agent.installed),
      ),
    [agents, settings, filters.agentIds, threadAgents],
  );
  const active =
    (scope === "verre" ? 1 : 0) +
    filters.agentIds.length +
    filters.sources.length +
    (filters.showArchived ? 1 : 0) +
    (filters.showHidden ? 1 : 0) +
    (filters.showInternal ? 1 : 0);
  const toggle = <T extends string>(list: T[], value: T) => (list.includes(value) ? list.filter((v) => v !== value) : [...list, value]);
  return (
    <Menu>
      <Tip label={t("sidebar.filter")}>
        <MenuTrigger
          render={
            <Button
              size="icon-xs"
              variant="ghost-muted"
              aria-label={t("sidebar.filter")}
              className={cn(active > 0 && "text-primary [--control-icon-color:var(--primary)]")}
            />
          }
        >
          <ListFilterIcon />
        </MenuTrigger>
      </Tip>
      <MenuPopup align="end" className="w-56">
        <MenuGroupLabel>{t("sidebar.filterScope")}</MenuGroupLabel>
        <MenuRadioGroup value={scope} onValueChange={(value) => setSidebarScope(value as SidebarScope)}>
          <MenuRadioItem value="all" closeOnClick={false}>
            {t("sidebar.scopeAllFull")}
          </MenuRadioItem>
          <MenuRadioItem value="verre" closeOnClick={false}>
            {t("sidebar.scopeVerreFull")}
          </MenuRadioItem>
        </MenuRadioGroup>
        {visibleAgents.length > 0 ? (
          <>
            <MenuSeparator />
            <MenuGroupLabel>{t("sidebar.filterAgents")}</MenuGroupLabel>
            {visibleAgents.map((agent) => (
              <MenuCheckboxItem
                key={agent.id}
                checked={filters.agentIds.includes(agent.id)}
                onCheckedChange={() => actions.setFilters({ agentIds: toggle(filters.agentIds, agent.id) })}
                closeOnClick={false}
              >
                <AgentIcon agentId={agent.id} className="size-3.5" />
                {agent.name}
              </MenuCheckboxItem>
            ))}
          </>
        ) : null}
        <MenuSeparator />
        <MenuCheckboxItem
          checked={filters.showInternal}
          onCheckedChange={(checked) => actions.setFilters({ showInternal: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showInternal")}
        </MenuCheckboxItem>
        <MenuCheckboxItem
          checked={filters.showArchived}
          onCheckedChange={(checked) => actions.setFilters({ showArchived: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showArchived")}
        </MenuCheckboxItem>
        <MenuCheckboxItem
          checked={filters.showHidden}
          onCheckedChange={(checked) => actions.setFilters({ showHidden: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showHidden")}
          {hiddenCount > 0 ? <span className="ms-auto text-xs tabular-nums text-muted-foreground">{hiddenCount}</span> : null}
        </MenuCheckboxItem>
        <MenuSeparator />
        <MenuGroupLabel>{t("sidebar.filterSources")}</MenuGroupLabel>
        <div className="grid grid-cols-2">
          {THREAD_SOURCES.map((source) => (
            <MenuCheckboxItem
              key={source}
              checked={filters.sources.includes(source)}
              onCheckedChange={() => actions.setFilters({ sources: toggle(filters.sources, source) })}
              closeOnClick={false}
            >
              {t(`source.${source}`)}
            </MenuCheckboxItem>
          ))}
        </div>
        {active > 0 ? (
          <MenuItem
            onClick={() => {
              setSidebarScope("all");
              actions.setFilters({ agentIds: [], sources: [], showArchived: false, showHidden: false, showInternal: false });
            }}
          >
            {t("sidebar.clearFilters")}
          </MenuItem>
        ) : null}
      </MenuPopup>
    </Menu>
  );
}

export function SidebarContent() {
  const t = useT();
  const sidebarKey = useBinding("sidebar");
  const paletteKey = useBinding("palette");
  const now = useNow(30_000);
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("sidebar");
  const brand = useSidebarBrand();
  const projects = useStore((s) => s.projects);
  const threads = useStore((s) => s.threads);
  const unreadCompleted = useStore((s) => s.unreadCompleted);
  const worktrees = useStore((s) => s.worktrees);
  const filters = useStore((s) => s.filters);
  const settings = useStore((s) => s.settings);
  const app = useStore((s) => s.app);
  const route = useStore((s) => s.route);
  const connection = useStore((s) => s.connection);
  const update = useUpdates(offeredUpdate);
  const updateLabel = !update
    ? null
    : update.installing
      ? t("update.sidebarUpdating")
      : t("update.sidebarPill", { version: `v${update.check?.latestVersion}` });
  const remoteDevice = useRemoteDevice();
  const hasHosts = useHasHosts();
  const threadsLoaded = useStore((s) => s.threadsLoaded);
  const activeId = route.view === "thread" ? route.threadId : null;
  const openSummary = useStore((s) => (activeId ? s.open[activeId]?.summary : undefined));
  const activityDays = usePrefs((s) => s.sidebarActivityDays);
  const hideDisabled = usePrefs((s) => s.hideDisabledAgentHistory);
  const scope = usePrefs((s) => s.sidebarScope);
  const minute = Math.floor(now / 60_000);
  const [renaming, setRenaming] = useState<ThreadSummary | null>(null);
  const [deleting, setDeleting] = useState<ThreadSummary | null>(null);

  const filtering = filters.agentIds.length > 0 || filters.sources.length > 0;
  const scoped = scope === "verre";
  const [frozen, setFrozen] = useState<Frozen | null>(null);
  const aiming = useRef<ReturnType<typeof setTimeout>>(undefined);
  const thaw = useCallback(() => {
    clearTimeout(aiming.current);
    setFrozen(null);
  }, []);
  useEffect(() => () => clearTimeout(aiming.current), []);
  const [held, setHeld] = useState<{ id: string; slot: number } | null>(null);
  const sidebarOrder = usePrefs((s) => s.sidebarOrder);

  useEffect(() => {
    setHeld((current) => (current?.id === activeId ? current : null));
  }, [activeId]);

  useEffect(() => {
    const candidates = projects
      .filter((project) => project.exists && !project.hidden && !isQuickChatFolder(project.path, projects, app))
      .slice(0, 24);
    for (const project of candidates) {
      if (!useStore.getState().worktrees[project.path]) {
        void actions.refreshWorktrees(project.path);
      }
    }
  }, [projects, app]);

  const groups = useMemo(() => {
    const at = (thread: ThreadSummary) => frozen?.at.get(thread.id) ?? thread.updatedAt;
    const byPinThenRecent = (a: ThreadSummary, b: ThreadSummary) => Number(b.pinned) - Number(a.pinned) || at(b) - at(a);
    const all = Object.values(threads)
      .filter((thread) => !thread.parent)
      .sort((a, b) => at(b) - at(a));
    const disabled = (agentId: string) =>
      hideDisabled && settings?.agents[agentId]?.enabled === false && !filters.agentIds.includes(agentId);
    // The open thread shows whatever the filters say, so a thread just started is never missing.
    const baseMatches = (thread: ThreadSummary) =>
      (thread.id === activeId ||
        ((scope === "all" || thread.source === "verre") &&
          (filters.agentIds.length === 0 || filters.agentIds.includes(thread.agentId)) &&
          (filters.sources.length === 0 || filters.sources.includes(thread.source)))) &&
      (!thread.internal || filters.showInternal || filters.sources.includes("exec")) &&
      (!isCatalogStub(thread) || filters.showInternal) &&
      !disabled(thread.agentId);
    const matches = (thread: ThreadSummary) => baseMatches(thread) && (filters.showArchived || !thread.archived);

    const knownByKey = new Map(projects.map((project) => [normalize(project.path), project]));
    const worktreeParent = new Map<string, { mainKey: string; label: string }>();
    for (const [cwdPath, info] of Object.entries(worktrees)) {
      if (!info?.isRepo || !info.mainRoot) continue;
      const mainKey = normalize(info.mainRoot);
      const mainProj = knownByKey.get(mainKey);
      if (!mainProj) continue;
      for (const wt of info.worktrees) {
        const wtKey = normalize(wt.path);
        if (wtKey === mainKey) continue;
        const proj = knownByKey.get(wtKey);
        if (proj?.pinned || Boolean(proj?.hidden) !== Boolean(mainProj.hidden)) continue;
        worktreeParent.set(wtKey, { mainKey, label: wt.branch ?? basename(wt.path) });
      }
      const selfKey = normalize(cwdPath);
      const selfProj = knownByKey.get(selfKey);
      if (selfKey !== mainKey && !worktreeParent.has(selfKey) && !selfProj?.pinned && Boolean(selfProj?.hidden) === Boolean(mainProj.hidden)) {
        const matched = info.worktrees.find((wt) => normalize(wt.path) === selfKey);
        worktreeParent.set(selfKey, { mainKey, label: matched?.branch ?? basename(cwdPath) });
      }
    }

    // Git forgets a removed worktree; its sessions stay with the repository they were part of.
    const ownRoots = new Set(Object.values(worktrees).flatMap((info) => (info?.mainRoot ? [normalize(info.mainRoot)] : [])));
    for (const project of projects) {
      const key = normalize(project.path);
      const mainKey = normalize(project.worktreeOf);
      const mainProj = project.worktreeOf ? knownByKey.get(mainKey) : undefined;
      if (!mainProj || mainKey === key || worktreeParent.has(key) || ownRoots.has(key)) continue;
      if (project.pinned || project.hidden !== mainProj.hidden) continue;
      worktreeParent.set(key, { mainKey, label: project.branch ?? basename(project.path) });
    }

    // Listed sessions of one folder already here, to set against the totals the host reports.
    const loaded = new Map<string, { own: number; automated: number }>();
    for (const thread of all) {
      const rawKey = normalize(thread.cwd);
      const count = loaded.get(rawKey) ?? { own: 0, automated: 0 };
      if (thread.internal || isCatalogStub(thread)) count.automated += 1;
      else count.own += 1;
      loaded.set(rawKey, count);
    }
    const byProject = new Map<string, ThreadSummary[]>();
    for (const thread of all) {
      if (!matches(thread)) continue;
      const rawKey = normalize(thread.cwd);
      const key = worktreeParent.get(rawKey)?.mainKey ?? rawKey;
      const list = byProject.get(key);
      if (list) list.push(thread);
      else byProject.set(key, [thread]);
    }
    for (const list of byProject.values()) list.sort(byPinThenRecent);
    const hiddenPaths = hiddenProjectKeys(projects);
    const quickKey = (key: string) => isQuickChatFolder(key, projects, app);
    const visiblePath = (key: string) => filters.showHidden || !hiddenPaths.has(key);

    const attention = holdSlot(
      frozen
        ? frozen.active.flatMap((id) => (threads[id] && (filters.showArchived || !threads[id].archived) ? [threads[id]] : []))
        : all.filter((thread) => isActiveRootThread(thread, filters, unreadCompleted)).sort(compareActive),
      held && held.id === activeId && threads[held.id]?.archived === false ? { thread: threads[held.id]!, slot: held.slot } : null,
    );
    const attentionIds = new Set(attention.map((thread) => thread.id));
    const pinnedThreads = all.filter(
      (thread) =>
        thread.pinned &&
        !thread.archived &&
        !attentionIds.has(thread.id) &&
        matches(thread) &&
        visiblePath(worktreeParent.get(normalize(thread.cwd))?.mainKey ?? normalize(thread.cwd)),
    );
    const archivedShelf = filters.showArchived
      ? []
      : all.filter(
          (thread) =>
            thread.archived &&
            baseMatches(thread) &&
            visiblePath(worktreeParent.get(normalize(thread.cwd))?.mainKey ?? normalize(thread.cwd)),
        );

    const quick = [...byProject.entries()]
      .filter(([key]) => quickKey(key) && visiblePath(key))
      .flatMap(([, list]) => list)
      .sort(byPinThenRecent);

    const shown = projects.filter(
      (project) =>
        (filters.showHidden || !project.hidden) &&
        !worktreeParent.has(normalize(project.path)) &&
        !quickKey(normalize(project.path)) &&
        (scope === "all" || project.pinned || project.threadCount === 0 || byProject.has(normalize(project.path))),
    );
    const known = new Set(projects.map((project) => normalize(project.path)));
    const other = [...byProject.entries()]
      .filter(([key]) => !known.has(key) && !worktreeParent.has(key) && !quickKey(key))
      .flatMap(([, list]) => list)
      .sort(byPinThenRecent);

    const suffixes = projectPlaces(projects);

    const activeThread = activeId ? (threads[activeId] ?? openSummary) : undefined;
    const rawActiveKey = activeThread ? normalize(activeThread.cwd) : null;
    const activeKey = rawActiveKey ? (worktreeParent.get(rawActiveKey)?.mainKey ?? rawActiveKey) : null;
    const turnedOff = new Set(all.filter((thread) => disabled(thread.agentId)).map((thread) => normalize(thread.cwd)));
    const cutoff = activityDays === 0 ? null : minute * 60_000 - activityDays * DAY;
    const workspaces: ProjectEntry[] = [];
    const older: ProjectEntry[] = [];
    const missing: ProjectEntry[] = [];
    for (const project of shown) {
      const key = normalize(project.path);
      const list = byProject.get(key) ?? [];
      const newest = list.reduce<number | null>((max, thread) => Math.max(max ?? 0, at(thread)), null);
      const latest = newest ?? (project.threadCount === 0 ? project.lastActivityAt : project.lastRootActivityAt);
      const busy = list.some((thread) => needsThreadAttention(thread) || !!unreadCompleted[thread.id]);
      const containsActive = key === activeKey || list.some((thread) => thread.id === activeId);
      // Folders the user added (no sessions of their own yet) or pinned stay listed even when empty.
      // "No threads" would not be true of a project whose agents are turned off.
      const emptied = project.added && list.length === 0 && !turnedOff.has(key);
      const manual = project.pinned || ((emptied || project.threadCount === 0) && !scoped);
      const entry = { project, key, list, latest: latest ?? 0, containsActive, manual, sticky: project.pinned || busy || containsActive };
      if (entry.sticky) workspaces.push(entry);
      else if (!project.exists || isScratchOrTempPath(project.path)) {
        if (list.length > 0) missing.push(entry);
      } else if ((list.length > 0 || manual) && (cutoff === null || latest === null || latest >= cutoff || emptied)) workspaces.push(entry);
      else older.push(entry);
    }
    workspaces.sort((a, b) => Number(b.project.pinned) - Number(a.project.pinned) || b.latest - a.latest);
    older.sort((a, b) => b.latest - a.latest);
    missing.sort((a, b) => b.latest - a.latest);
    return { workspaces, older, missing, other, quick, attention, attentionIds, pinnedThreads, archivedShelf, worktreeParent, suffixes, loaded, all, disabledHidden: turnedOff.size > 0 };
  }, [threads, projects, worktrees, unreadCompleted, filters, settings, app, hideDisabled, activityDays, minute, activeId, openSummary, scope, scoped, held, frozen]);
  const freeze = () => {
    clearTimeout(aiming.current);
    aiming.current = setTimeout(thaw, AIM_MS);
    setFrozen((current) => current ?? { active: groups.attention.map((thread) => thread.id), at: new Map(groups.all.map((thread) => [thread.id, thread.updatedAt])) });
  };

  const projectExpanded = useStore((s) => s.projectExpanded);
  const projectCursors = useStore((s) => s.projectCursors);
  const threadsCursor = useStore((s) => s.threadsCursor);
  const groupsOpen = usePrefs((s) => s.sidebarGroupsOpen);
  const [expandedMore, setExpandedMore] = useState<Record<string, boolean>>({});
  const [childrenOpen, setChildrenOpen] = useState<Record<string, boolean>>({});
  const [childrenLoading, setChildrenLoading] = useState<Record<string, boolean>>({});
  const toggleMore = useCallback((path: string) => setExpandedMore((current) => ({ ...current, [path]: !current[path] })), []);
  const toggleSection = useCallback((group: SectionGroup, open: boolean) => setSidebarGroupOpen(group, open), []);
  const toggleGroup = useCallback((group: string, open: boolean) => setSidebarGroupOpen(group, open), []);
  const toggleChildren = useCallback((threadId: string) => {
    const open = !childrenOpen[threadId];
    setChildrenOpen((current) => ({ ...current, [threadId]: open }));
    if (!open) return;
    setChildrenLoading((current) => ({ ...current, [threadId]: true }));
    void actions
      .fetchChildren(threadId)
      .catch((error: unknown) => toast.error(errorMessage(error)))
      .finally(() => setChildrenLoading((current) => ({ ...current, [threadId]: false })));
  }, [childrenOpen]);

  const childrenOf = useMemo(() => {
    const map = new Map<string, ThreadSummary[]>();
    const wanted = new Set(Object.keys(childrenOpen).filter((id) => childrenOpen[id]));
    if (wanted.size === 0) return map;
    for (const thread of Object.values(threads)) {
      const parent = thread.parent?.threadId;
      if (!parent || !wanted.has(parent)) continue;
      const list = map.get(parent);
      if (list) list.push(thread);
      else map.set(parent, [thread]);
    }
    for (const list of map.values()) list.sort((a, b) => b.updatedAt - a.updatedAt);
    return map;
  }, [threads, childrenOpen]);

  const rows = useMemo(() => {
    const out: SidebarRow[] = [];
    // The project each listed thread belongs to, when they come from more than one: naming the same
    // project on every row would only squeeze the titles. A quick chat has none.
    const contextsOf = (list: ThreadSummary[]) => {
      const folders = list.map((thread) => {
        if (isQuickChatFolder(thread.cwd, projects, app)) return undefined;
        const mainKey = groups.worktreeParent.get(normalize(thread.cwd))?.mainKey;
        return projects.find((project) => normalize(project.path) === mainKey)?.path ?? thread.cwd ?? undefined;
      });
      const several = new Set(folders.map((folder) => folder && normalize(folder))).size > 1;
      return folders.map((folder) => (several && folder ? basename(folder) || undefined : undefined));
    };
    const explicit = (path: string): boolean | undefined => projectExpanded[path] ?? projectExpanded[normalize(path)];
    const activeThread = activeId ? (threads[activeId] ?? openSummary) : undefined;

    const pushThread = (thread: ThreadSummary, section: "active" | "pinned" | "quick" | "project" | "archived", context?: string, slot?: number) => {
      const inProject = section === "project";
      const open = thread.childCount > 0 && !!childrenOpen[thread.id];
      // A thread already listed as Active is highlighted there only.
      const echo = section !== "active" && groups.attentionIds.has(thread.id);
      const branch = groups.worktreeParent.get(normalize(thread.cwd))?.label;
      out.push({ kind: "thread", key: `${section}:${thread.id}`, thread, inProject, context, branch, childrenOpen: open, slot, echo, inPinned: section === "pinned" });
      if (!open) return;
      const children = childrenOf.get(thread.id) ?? [];
      if (children.length === 0) {
        out.push({ kind: "empty", key: `ce:${section}:${thread.id}`, text: childrenLoading[thread.id] ? t("common.loading") : t("drawer.noChildren"), inProject, nested: true });
      }
      for (const child of children) out.push({ kind: "thread", key: `c:${section}:${thread.id}:${child.id}`, thread: child, inProject, parentId: thread.id });
    };

    if (groups.attention.length > 0) {
      out.push({ kind: "heading", key: "h:active", heading: "active", count: groups.attention.length });
      const contexts = contextsOf(groups.attention);
      for (const [slot, thread] of groups.attention.entries()) {
        pushThread(thread, "active", contexts[slot], slot);
      }
    }

    if (groups.pinnedThreads.length > 0) {
      out.push({ kind: "heading", key: "h:pinned", heading: "pinned", count: groups.pinnedThreads.length });
      const contexts = contextsOf(groups.pinnedThreads);
      for (const [index, thread] of groups.pinnedThreads.entries()) {
        pushThread(thread, "pinned", contexts[index]);
      }
    }

    const quickSection = () => {
      const quick = groups.quick;
      if (quick.length === 0) return;
      out.push({ kind: "heading", key: "h:quick", heading: "quick", count: quick.length });
      const expanded = !!expandedMore[QUICK_KEY];
      const activeIndex = quick.findIndex((thread) => thread.id === activeId);
      const limit = expanded ? quick.length : Math.max(PAGE, activeIndex + 1);
      for (const thread of quick.slice(0, limit)) pushThread(thread, "quick");
      const hidden = quick.length - Math.min(limit, quick.length);
      if (hidden > 0 || expanded) out.push({ kind: "more", key: "m:quick", path: QUICK_KEY, hidden, remote: 0, expanded, flat: true });
    };

    const remoteFor = (entry: ProjectEntry) => {
      if (filtering || scoped || entry.key === "" || projectCursors[entry.project.path] === null) return 0;
      const { own, automated } = groups.loaded.get(entry.key) ?? { own: 0, automated: 0 };
      const { rootThreadCount, rootThreadCountWithInternal } = entry.project;
      if (!filters.showInternal) return Math.max(0, rootThreadCount - own);
      // A host older than the count reports none.
      return Math.max(0, Math.max(rootThreadCountWithInternal ?? 0, rootThreadCount) - own - automated);
    };
    // A folder discovered from history whose threads are all filtered out (archived, internal,
    // another agent) would render as an empty row; only added, pinned or active folders stay.
    const listed = (entry: ProjectEntry) =>
      filtering ? entry.list.length > 0 || entry.containsActive : entry.list.length > 0 || entry.manual || entry.sticky || remoteFor(entry) > 0;

    const add = (entry: ProjectEntry, defaultExpanded: boolean, suffix?: string) => {
      const { project, list } = entry;
      const remote = remoteFor(entry);
      const collapsed = !(explicit(project.path) ?? defaultExpanded);
      const attention = !collapsed
        ? null
        : list.some((thread) => threadAttention(thread) === "input")
          ? "bg-warning"
          : list.some(hasUnseenFailure)
            ? "bg-destructive"
            : list.some((thread) => thread.status === "running" || !!unreadCompleted[thread.id])
              ? "bg-info"
              : null;
      const eligible = (thread: ThreadSummary) =>
        normalize(thread.cwd) === entry.key &&
        (thread.status === "idle" || thread.status === "error") &&
        !thread.archived &&
        !thread.pinned &&
        !thread.openQuestion &&
        !thread.internal;
      const archivable = list.filter(eligible).length;
      const unloaded = entry.key !== "" && projectCursors[project.path] !== null && project.rootThreadCount > (groups.loaded.get(entry.key)?.own ?? 0);
      const nothingToArchive = !unloaded && !groups.all.some(eligible);
      out.push({ kind: "project", key: `p:${project.path}`, project, suffix, count: list.length, archivable, nothingToArchive, collapsed, attention });
      if (collapsed) return;
      const automated = filters.showInternal ? list.filter((thread) => thread.internal) : [];
      const normal = automated.length > 0 ? list.filter((thread) => !thread.internal) : list;
      if (list.length === 0) {
        if (remote > 0) out.push({ kind: "more", key: `m:${project.path}`, path: project.path, hidden: 0, remote, expanded: true });
        else out.push({ kind: "empty", key: `e:${project.path}`, text: project.exists ? t("sidebar.noThreads") : t("sidebar.missing"), inProject: true });
        return;
      }
      const expanded = !!expandedMore[project.path];
      const activeIndex = normal.findIndex((thread) => thread.id === activeId || thread.id === activeThread?.parent?.threadId);
      const limit = expanded ? normal.length : Math.max(PAGE, activeIndex + 1);
      for (const thread of normal.slice(0, limit)) {
        pushThread(thread, "project");
      }
      const hidden = normal.length - Math.min(limit, normal.length);
      if (hidden > 0 || remote > 0 || expanded) out.push({ kind: "more", key: `m:${project.path}`, path: project.path, hidden, remote, expanded });
      if (automated.length > 0) {
        const group = `auto:${project.path}`;
        const open = groupsOpen[group] ?? automated.some((thread) => thread.id === activeId);
        out.push({ kind: "subgroup", key: `g:${project.path}`, group, count: automated.length, open });
        if (open) for (const thread of automated) pushThread(thread, "project");
      }
    };

    const section = (group: SectionGroup, entries: ProjectEntry[], extra: ProjectEntry | null) => {
      const count = entries.length + (extra ? 1 : 0);
      if (count === 0) return;
      const open = groupsOpen[group] ?? false;
      out.push({ kind: "section", key: `section:${group}`, group, count, open });
      if (!open) return;
      for (const entry of entries) add(entry, false, groups.suffixes.get(entry.project.path));
      if (extra) add(extra, false);
    };

    const projectsSection = () => {
      out.push({ kind: "heading", key: "h:projects", heading: "projects", count: 0 });
      const start = out.length;
      const ruleExpanded = (entry: ProjectEntry) =>
        entry.project.pinned ||
        entry.containsActive ||
        entry.list.some((thread) => thread.status === "running" || thread.status === "awaiting_input");
      const workspaces = groups.workspaces.filter(listed);
      const fallback = workspaces.some(ruleExpanded) ? null : (workspaces[0]?.project.path ?? null);
      for (const entry of workspaces) add(entry, ruleExpanded(entry) || entry.project.path === fallback, groups.suffixes.get(entry.project.path));
      section("older", groups.older.filter(listed), null);
      const otherEntry: ProjectEntry | null =
        groups.other.length > 0
          ? {
              project: {
                path: "",
                name: t("sidebar.other"),
                exists: true,
                pinned: false,
                hidden: false,
                added: false,
                threadCount: 0,
                rootThreadCount: 0,
                rootThreadCountWithInternal: 0,
                lastActivityAt: null,
                lastRootActivityAt: null,
              },
              key: "",
              list: groups.other,
              latest: groups.other[0]!.updatedAt,
              containsActive: false,
              manual: false,
              sticky: false,
            }
          : null;
      section("missing", groups.missing.filter(listed), otherEntry);
      if (out.length === start && threadsLoaded) {
        const hiddenProjects = !filters.showHidden && projects.some((project) => project.hidden);
        if (filtering || scoped) {
          out.push({ kind: "empty", key: "e:projects", text: t("sidebar.noMatches") });
        } else if (!hiddenProjects && !groups.disabledHidden) {
          out.push({ kind: "empty", key: "e:projects", text: t("sidebar.noProjects") });
        }
        if (hiddenProjects) {
          out.push({ kind: "hint", key: "e:hidden", text: t("sidebar.hiddenEmpty"), action: t("sidebar.showHidden"), onAction: () => actions.setFilters({ showHidden: true }) });
        }
        if (groups.disabledHidden) {
          out.push({ kind: "hint", key: "e:disabled", text: t("sidebar.disabledEmpty"), action: t("sidebar.showDisabled"), onAction: () => setHideDisabledAgentHistory(false) });
        }
      }
    };

    if (sidebarOrder === "quickChats") {
      quickSection();
      projectsSection();
    } else {
      projectsSection();
      quickSection();
    }
    if (groups.archivedShelf.length > 0) {
      const open = groupsOpen.archived ?? groups.archivedShelf.some((thread) => thread.id === activeId);
      out.push({ kind: "section", key: "section:archived", group: "archived", count: groups.archivedShelf.length, open });
      if (open) {
        const expanded = !!expandedMore["\u0000archived"];
        const limit = expanded ? groups.archivedShelf.length : Math.max(PAGE * 2, groups.archivedShelf.findIndex((th) => th.id === activeId) + 1);
        const contexts = contextsOf(groups.archivedShelf);
        for (const [index, thread] of groups.archivedShelf.slice(0, limit).entries()) {
          pushThread(thread, "archived", contexts[index]);
        }
        const hidden = groups.archivedShelf.length - Math.min(limit, groups.archivedShelf.length);
        if (hidden > 0 || expanded) out.push({ kind: "more", key: "m:archived", path: "\u0000archived", hidden, remote: 0, expanded, flat: true });
      }
    }
    if (threadsCursor) out.push({ kind: "loadall", key: "loadall" });
    return out;
  }, [
    groups,
    unreadCompleted,
    projectExpanded,
    expandedMore,
    groupsOpen,
    childrenOpen,
    childrenLoading,
    childrenOf,
    activeId,
    threads,
    openSummary,
    filtering,
    scoped,
    filters.showInternal,
    filters.showHidden,
    t,
    app,
    projects,
    projectCursors,
    threadsCursor,
    threadsLoaded,
    sidebarOrder,
  ]);

  return (
    <RenameContext value={setRenaming}>
      <DeleteContext value={setDeleting}>
      <div className="flex h-full min-h-0 flex-col select-none">
        <div {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-1 ps-[17px] pe-2.5", chromeClass)}>
          {brand ? (
            <>
              <VerreMark className="size-4.5" />
              {hasHosts ? (
                <span className="flex min-w-0 flex-1"><HostSwitcher /></span>
              ) : (
                <span className="ms-1 flex-1 truncate font-medium text-sm tracking-tight">{remoteDevice && app ? app.hostname : t("app.name")}</span>
              )}
            </>
          ) : null}
          <Tip label={sidebarKey ? `${t("sidebar.collapse")} · ${formatShortcut(sidebarKey)}` : t("sidebar.collapse")}>
            <Button
              size={brand ? "icon-xs" : "icon-sm"}
              variant="ghost-muted"
              aria-label={t("sidebar.collapse")}
              className={cn("max-md:hidden", !brand && "-ms-1.5")}
              onClick={actions.toggleSidebar}
            >
              <PanelLeftCloseIcon />
            </Button>
          </Tip>
          {!brand && hasHosts ? <HostSwitcher /> : null}
        </div>
        <div className="flex shrink-0 flex-col gap-1 px-2 pb-2">
          <div className="flex items-center gap-1 pointer-coarse:gap-1.5">
            <Tip label={paletteKey ? `${t("sidebar.search")} · ${formatShortcut(paletteKey)}` : t("sidebar.search")} side="bottom">
              <button
                type="button"
                aria-keyshortcuts={ariaShortcut(paletteKey)}
                onClick={() => useStore.setState({ paletteOpen: true })}
                className={cn(
                  rowBase,
                  "h-8 min-w-0 flex-1 gap-2.5 rounded-(--control-radius) px-(--sidebar-row-content-inset) text-sm text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active",
                )}
              >
                <SearchIcon className="size-4 shrink-0 text-sidebar-muted-foreground transition-colors group-hover/sidebar-row:text-sidebar-foreground" />
                <span className="min-w-0 flex-1 truncate font-medium">{t("sidebar.search")}</span>
              </button>
            </Tip>
            <Tip label={t("sidebar.newThread")} side="bottom">
              <Button
                size="icon-sm"
                variant="ghost-muted"
                aria-label={t("sidebar.newThread")}
                aria-current={route.view === "new" && !route.projectPath ? "page" : undefined}
                onClick={() => startThread(null)}
                className="size-7 shrink-0 text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active pointer-coarse:after:min-w-9"
              >
                <SquarePenIcon />
              </Button>
            </Tip>
          </div>
          {scope === "verre" ? (
            <div className="mt-1 flex items-center px-1">
              <button
                type="button"
                onClick={() => setSidebarScope("all")}
                className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-sidebar-border/80 bg-sidebar-row-hover/70 px-2 text-xs text-sidebar-foreground/85 transition-colors hover:bg-sidebar-row-hover hover:text-sidebar-foreground"
              >
                <span>{t("sidebar.scopeVerreFull")}</span>
                <XIcon className="size-3 text-sidebar-muted-foreground" />
              </button>
            </div>
          ) : null}
        </div>
        <VirtualRows
          rows={rows}
          activeId={activeId}
          now={now}
          onToggleMore={toggleMore}
          onToggleSection={toggleSection}
          onToggleGroup={toggleGroup}
          onToggleChildren={toggleChildren}
          onHold={setHeld}
          onAim={freeze}
          onLeave={thaw}
        />
        <footer className="flex shrink-0 items-center justify-between gap-2 px-2 pt-1 pb-[calc(0.5rem+env(safe-area-inset-bottom))]">
          <div className="flex shrink-0 items-center gap-1">
            <Tip label={t("sidebar.settings")}>
              <button
                type="button"
                aria-label={t("sidebar.settings")}
                onClick={() => actions.navigate({ view: "settings", section: "general" })}
                className={cn(
                  "inline-flex size-8 shrink-0 cursor-pointer select-none items-center justify-center rounded-(--control-radius) text-sidebar-muted-foreground/80 outline-none transition-colors hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
                  route.view === "settings" && "bg-sidebar-row-active text-sidebar-foreground",
                )}
              >
                <SettingsIcon className="size-4 shrink-0" />
              </button>
            </Tip>
            <UsageOverviewButton />
          </div>
          {!remoteDevice && update ? (
            <button
              type="button"
              onClick={() => actions.navigate({ view: "settings", section: "about" })}
              title={updateLabel ?? undefined}
              className="inline-flex h-7 min-w-0 flex-1 cursor-pointer items-center gap-1.5 rounded-full border border-sidebar-border/80 bg-sidebar-row-hover/80 px-2.5 text-xs font-medium text-sidebar-foreground transition-colors hover:bg-sidebar-row-active"
            >
              {update.installing ? <Spinner className="size-3 shrink-0" /> : <ArrowUpCircleIcon className="size-3.5 shrink-0 text-primary" />}
              <span className="min-w-0 truncate">{updateLabel}</span>
            </button>
          ) : null}
          {connection !== "open" ? (
            <Tip label={t("conn.lost")}>
              <span className="me-1 inline-flex items-center">
                <span className="size-1.5 rounded-full bg-warning animate-status-pulse" aria-label={t("conn.lost")} />
              </span>
            </Tip>
          ) : null}
        </footer>
      </div>
      {renaming ? (
        <RenameDialog
          open
          onOpenChange={(open) => !open && setRenaming(null)}
          threadId={renaming.id}
          agentId={renaming.agentId}
          title={threadLabel(renaming)}
        />
      ) : null}
      {deleting ? <DeleteThreadDialog thread={deleting} onOpenChange={(open) => !open && setDeleting(null)} /> : null}
      </DeleteContext>
    </RenameContext>
  );
}

interface ProjectEntry {
  project: Project;
  key: string;
  list: ThreadSummary[];
  latest: number;
  containsActive: boolean;
  /** Added by the user or pinned: listed even with no visible threads. */
  manual: boolean;
  /** Pinned, busy or holding the open thread: always in the main list. */
  sticky: boolean;
}
