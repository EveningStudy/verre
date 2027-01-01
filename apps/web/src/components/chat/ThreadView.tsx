import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ChevronRightIcon,
  CodeIcon,
  CopyIcon,
  CornerDownRightIcon,
  CornerLeftUpIcon,
  DownloadIcon,
  FileDiffIcon,
  FolderGit2Icon,
  FolderOpenIcon,
  GitBranchIcon,
  GitForkIcon,
  LockIcon,
  MessageCircleQuestionMarkIcon,
  MoreHorizontalIcon,
  PencilIcon,
  PinIcon,
  PinOffIcon,
  ScrollTextIcon,
  SquareArrowOutUpRightIcon,
  SquareTerminalIcon,
} from "lucide-react";
import { type SyntheticEvent, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ItemOf, ThreadSummary } from "~/api/types";
import { type MessageKey, useT } from "~/i18n";
import { threadLabel, tildePath } from "~/lib/format";
import { projectLabel } from "~/lib/projects";
import { exportThreadAsMarkdown } from "~/lib/exportThread";
import { digitOf } from "~/lib/digit";
import { revealHidden } from "~/lib/hiddenText";
import { formatShortcut, useBinding } from "~/lib/keyboard";
import { cn, copyText } from "~/lib/utils";
import { type OpenThread, actions, canAskSide, useAgentGone, useCanManageHost, useIsLocalDesktop, useStore } from "~/state/store";
import { rememberAgentOption, usePrefs } from "~/state/prefs";
import { isBusy } from "~/state/threadState";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { DeleteThreadDialog } from "../DeleteThreadDialog";
import { changedCount, useEditedFiles } from "../drawer/ChangesPanel";
import { RightDrawer } from "../RightDrawer";
import { MobileSidebarButton } from "../Shell";
import { isQuickChatFolder, isScratchOrTempPath } from "~/lib/quickChats";
import { AutoAllowBadge, ThreadToolRequestMenuItems } from "../AutoAllow";
import { ThreadConnectionMenuItem, ThreadCopyMarkdownMenuItem, ThreadDeleteMenuItem, ThreadResumeMenuItem, ThreadUnreadMenuItem, toggleThreadArchive } from "../ThreadMenuActions";
import { Button } from "../ui/button";
import { Menu, MenuItem, MenuPopup, MenuSeparator, MenuTrigger, Tip } from "../ui/overlay";
import { Badge, Spinner } from "../ui/primitives";
import { useHeaderChromeClass, useIntegratedTitleBar, useWindowDragProps } from "../WindowChrome";
import { RpcFailure } from "~/api/protocol";
import { Composer, focusComposer, hasKeyboard } from "./Composer";
import { RequestItem } from "./Items";
import { SignInCard } from "./NewThread";
import { prepare, recordedLabel } from "./optionChoices";
import { sourceLabel } from "./sourceLabel";
import { Timeline } from "./Timeline";
import { isPendingRequest } from "./turnFold";

let expandChildrenOnLoad = new URLSearchParams(location.search).get("expand") === "children";

const MAX_AUTO_RETRIES = 2;

export function ThreadView({ threadId }: { threadId: string }) {
  const t = useT();
  const thread = useStore((s) => s.open[threadId]);
  const summary = useStore((s) => s.threads[threadId] ?? s.open[threadId]?.summary);
  const [failure, setFailure] = useState<unknown>(null);
  const [attempt, setAttempt] = useState(0);
  const [autoRetries, setAutoRetries] = useState(0);
  const agent = useStore((s) => s.agents.find((a) => a.id === (summary?.agentId ?? threadId.split(":")[0])));

  useEffect(() => {
    setAutoRetries(0);
  }, [threadId]);

  useEffect(() => {
    let active = true;
    setFailure(null);
    actions.retain(threadId);
    actions.openThread(threadId).catch((error: unknown) => {
      if (active) setFailure(error ?? true);
    });
    return () => {
      active = false;
      actions.release(threadId);
    };
  }, [threadId, attempt]);

  const disconnected = failure instanceof RpcFailure && failure.code === "disconnected";
  const retryExhausted = disconnected && autoRetries >= MAX_AUTO_RETRIES;
  const connection = useStore((s) => s.connection);
  useEffect(() => {
    if (!disconnected || connection !== "open") return;
    if (autoRetries < MAX_AUTO_RETRIES) {
      setAutoRetries((n) => n + 1);
      setAttempt((n) => n + 1);
    }
  }, [disconnected, connection, autoRetries]);

  useEffect(() => {
    if (thread) setAutoRetries(0);
  }, [thread]);

  useEffect(() => {
    if (retryExhausted) actions.clearResumedThread(threadId);
  }, [retryExhausted, threadId]);

  const firstChild = useStore((s) => {
    if (!expandChildrenOnLoad) return undefined;
    for (const item of s.open[threadId]?.items ?? []) if (item.type === "tool_call" && item.childThreadIds[0]) return item.childThreadIds[0];
    return undefined;
  });
  useEffect(() => {
    if (!firstChild || !expandChildrenOnLoad) return;
    expandChildrenOnLoad = false;
    actions.openChildDrawer(firstChild);
  }, [firstChild]);

  const retry = () => {
    setAutoRetries(0);
    setAttempt((n) => n + 1);
  };

  const leaveThread = () => {
    actions.navigate({ view: "empty" }, true);
    if (!window.matchMedia?.("(min-width: 48rem)").matches) {
      useStore.setState({ mobileSidebarOpen: true });
    }
  };

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        {summary ? <ThreadHeader thread={thread} threadId={threadId} /> : <BareHeader loading={!failure} />}
        {failure && !thread ? (
          <div className="flex flex-1 flex-col items-center justify-center gap-3 px-(--workspace-gutter) text-center text-sm text-muted-foreground">
            {needsAuth(failure) && agent ? (
              <SignInCard agent={agent} onDone={retry} />
            ) : disconnected && !retryExhausted ? (
              <span className="flex items-center gap-2">
                <Spinner className="size-3.5" />
                {t("thread.reconnecting")}
              </span>
            ) : retryExhausted ? (
              <>
                <span className="max-w-md">{t("thread.loadDisconnected")}</span>
                <div className="flex flex-wrap items-center justify-center gap-2">
                  <Button size="sm" variant="outline" onClick={retry}>
                    {t("common.retry")}
                  </Button>
                  <Button size="sm" variant="ghost" onClick={leaveThread}>
                    {t("thread.backToList")}
                  </Button>
                </div>
              </>
            ) : (
              <>
                <span>{t("thread.notFound")}</span>
                {failure instanceof RpcFailure ? <span className="max-w-lg text-center text-xs">{failure.message}</span> : null}
                <div className="flex flex-wrap items-center justify-center gap-2">
                  <Button size="sm" variant="outline" onClick={retry}>
                    {t("common.retry")}
                  </Button>
                  <Button size="sm" variant="ghost" onClick={leaveThread}>
                    {t("thread.backToList")}
                  </Button>
                </div>
              </>
            )}
          </div>
        ) : (
          <>
            <Timeline threadId={threadId} dockRequests isPrimary />
            <div className="shrink-0 px-(--workspace-gutter) pb-[calc(0.75rem+env(safe-area-inset-bottom))]">
              {thread ? (
                <>
                  <ThreadNews key={threadId} thread={thread} />
                  <DockedRequests thread={thread} />
                  <ThreadComposer thread={thread} />
                </>
              ) : null}
            </div>
          </>
        )}
      </div>
      <RightDrawer threadId={threadId} />
    </div>
  );
}

/** Tells a screen reader what others see happen: the agent asks for something, or its turn ends. */
function ThreadNews({ thread }: { thread: OpenThread }) {
  const t = useT();
  const agent = useStore((s) => s.agents.find((info) => info.id === thread.summary.agentId)?.name) ?? thread.summary.agentId;
  const asked = useMemo(() => thread.items.findLast(isPendingRequest), [thread.items]);
  const ended = useMemo(() => thread.items.findLast((item): item is ItemOf<"turn_end"> => item.type === "turn_end"), [thread.items]);
  const busy = isBusy(thread.summary);
  // Where the last turn had ended when this one began. Undoing turns leaves an earlier one last, which is no news.
  const [turn, setTurn] = useState({ busy, after: busy ? (ended?.ordinal ?? -1) : Infinity });
  if (turn.busy !== busy) setTurn({ busy, after: busy ? (ended?.ordinal ?? -1) : turn.after });
  let news = "";
  if (asked) {
    const questions = asked.body.type === "questions" ? asked.body.questions.map((question) => question.text) : [];
    const detail = asked.detail && asked.detail !== asked.title ? [asked.detail] : [];
    news = [t("request.waiting"), asked.title, ...detail, ...questions].map(revealHidden).join(". ");
  } else if (ended && !busy && ended.ordinal > turn.after) {
    news = t("item.said", { who: agent, text: t(turnEndKey(ended.stopReason)) });
  }
  // Only a change to a region that is already there is read out.
  const [said, setSaid] = useState("");
  useEffect(() => setSaid(news), [news]);
  return (
    <div role="status" className="sr-only">
      {said}
    </div>
  );
}

function turnEndKey(reason: ItemOf<"turn_end">["stopReason"]): MessageKey {
  if (reason === "cancelled" || reason === "error") return `item.stop.${reason}`;
  if (reason === "max_tokens" || reason === "refusal") return `item.stopNote.${reason}`;
  return "notify.finished";
}

const SETTLE_MS = 500;

/** Questions and approvals the agent is waiting on sit above the composer, outside the scroller, so
 * reading back through the thread never hides them. The oldest stays next to the composer and newer
 * ones stack above it, so none ever takes the place of one the user is about to click. */
function DockedRequests({ thread }: { thread: OpenThread }) {
  const pending = useMemo(() => thread.items.filter(isPendingRequest), [thread.items]);
  const threadId = thread.summary.id;

  if (pending.length === 0) return null;
  return (
    <div className="mx-auto mb-2 flex max-h-[55vh] w-full max-w-(--chat-box-max-width) flex-col-reverse gap-2 overflow-y-auto">
      {pending.map((item, index) => (
        <DockedRequest key={item.id} item={item} threadId={threadId} below={pending[index - 1]?.id ?? null} />
      ))}
    </div>
  );
}

/** A card that just appeared, or just moved into the place of an answered one, ignores the click
 * that was meant for what was there before. */
function DockedRequest({ item, threadId, below }: { item: ItemOf<"request">; threadId: string; below: string | null }) {
  const placedAt = useRef(0);
  useLayoutEffect(() => {
    placedAt.current = performance.now();
  }, [below]);
  const cardRef = useRef<HTMLDivElement>(null);
  const hadFocus = useRef(false);
  useLayoutEffect(() => {
    const card = cardRef.current;
    // Answered: what the user types next is meant for the message box, not for a card that is gone.
    return () => {
      const active = document.activeElement;
      if (hadFocus.current && hasKeyboard() && (!active || active === document.body || card?.contains(active))) focusComposer(threadId);
    };
  }, [threadId]);
  const early = (event: SyntheticEvent) => {
    if (performance.now() - placedAt.current >= SETTLE_MS) return;
    event.preventDefault();
    event.stopPropagation();
  };
  return (
    <div
      ref={cardRef}
      data-item-id={item.id}
      data-docked-request
      className="shrink-0"
      onFocusCapture={() => { hadFocus.current = true; }}
      onBlurCapture={(event) => { if (event.relatedTarget) hadFocus.current = false; }}
      onPointerDownCapture={() => { hadFocus.current = true; }}
      onClickCapture={early}
      onKeyDownCapture={(event) => {
        if (event.ctrlKey || event.altKey || event.metaKey) return;
        if (digitOf(event) || event.key === "Enter" || event.key === " ") early(event);
      }}
    >
      <RequestItem item={item} threadId={threadId} />
    </div>
  );
}

function BareHeader({ loading }: { loading: boolean }) {
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("main");
  return (
    <header {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", chromeClass)}>
      <MobileSidebarButton />
      {loading ? <Spinner className="size-3.5 text-muted-foreground" /> : null}
    </header>
  );
}

function InlineTitle({ threadId, title, editing, onEditingChange }: { threadId: string; title: string; editing: boolean; onEditingChange: (editing: boolean) => void }) {
  const t = useT();
  const settled = useRef(false);
  useEffect(() => {
    if (editing) settled.current = false;
  }, [editing]);
  const finish = (value: string | null) => {
    if (settled.current) return;
    settled.current = true;
    const next = value?.trim();
    if (next && next !== title) void actions.updateThread(threadId, { title: next });
    onEditingChange(false);
  };
  if (editing) {
    return (
      <input
        autoFocus
        defaultValue={title}
        aria-label={t("thread.renameTitle")}
        data-no-drag
        onFocus={(event) => event.currentTarget.select()}
        onKeyDown={(event) => {
          if (event.nativeEvent.isComposing || event.keyCode === 229) return;
          if (event.key === "Enter") {
            event.preventDefault();
            finish(event.currentTarget.value);
          } else if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            finish(null);
          }
        }}
        onBlur={(event) => finish(event.currentTarget.value)}
        className="-mx-1 h-6 min-w-0 flex-1 rounded-sm bg-transparent px-1 text-sm font-medium text-foreground outline-none ring-2 ring-ring/40"
      />
    );
  }
  return (
    <h1
      data-no-drag
      onDoubleClick={() => onEditingChange(true)}
      title={t("thread.renameDblClick")}
      className="min-w-0 cursor-default truncate text-sm font-medium text-foreground select-none"
    >
      {title}
    </h1>
  );
}

function useChildren(threadId: string) {
  const threads = useStore((s) => s.threads);
  return useMemo(() => Object.values(threads).filter((thread) => thread.parent?.threadId === threadId), [threads, threadId]);
}

function SubSessionsPill({ summary }: { summary: ThreadSummary }) {
  const t = useT();
  const children = useChildren(summary.id);
  const drawer = useStore((s) => s.rightDrawer);
  const count = Math.max(summary.childCount, children.length);
  if (count === 0) return null;
  const active =
    (drawer?.kind === "children" && drawer.parentId === summary.id) ||
    (drawer?.kind === "child" && children.some((child) => child.id === drawer.threadId));
  const running = children.some((child) => child.status === "running" || child.status === "awaiting_input");
  return (
    <Tip label={t("thread.subSessions", { n: count })}>
      <Button
        size="xs"
        variant="ghost-muted"
        aria-pressed={active}
        className={cn("tabular-nums", active && "bg-accent text-foreground")}
        onClick={() => {
          if (active) actions.closeDrawer();
          else if (count === 1 && children.length === 1) actions.openChildDrawer(children[0]!.id, summary.id);
          else actions.openChildrenDrawer(summary.id);
        }}
      >
        {running ? <Spinner className="size-3 text-info-foreground" /> : <CornerDownRightIcon />}
        {count}
      </Button>
    </Tip>
  );
}

function SidePill({ threadId }: { threadId: string }) {
  const t = useT();
  const count = useStore((s) => (s.open[threadId]?.sideAnswers.length ?? 0) + (s.sideQuestions[threadId]?.length ?? 0));
  const pending = useStore((s) => !!s.sideQuestions[threadId]?.some((entry) => entry.error === null));
  const active = useStore((s) => s.rightDrawer?.kind === "side");
  if (count === 0) return null;
  return (
    <Tip label={t("side.pill", { n: count })}>
      <Button
        size="xs"
        variant="ghost-muted"
        aria-pressed={active}
        aria-label={t("side.pill", { n: count })}
        className={cn("tabular-nums", active && "bg-accent text-foreground")}
        onClick={() => (active ? actions.closeDrawer() : actions.openSideDrawer())}
      >
        {pending ? <Spinner className="size-3 text-info-foreground" /> : <MessageCircleQuestionMarkIcon />}
        {count}
      </Button>
    </Tip>
  );
}

function ChangesPill({ threadId, cwd }: { threadId: string; cwd: string | null }) {
  const t = useT();
  const changesShortcut = formatShortcut(useBinding("changes"));
  const status = useStore((s) => (cwd ? s.gitStatus[cwd] : undefined));
  const edited = useEditedFiles(threadId);
  const active = useStore((s) => s.rightDrawer?.kind === "changes");
  const git = status?.isRepo ? status.files : [];
  const fromGit = git.length > 0;
  const count = fromGit ? changedCount(status!) : edited.length;
  const conflicts = git.some((file) => file.status === "conflicted");
  if (count === 0) return null;
  const additions = fromGit ? git.reduce((sum, file) => sum + (file.additions ?? 0), 0) : edited.reduce((sum, file) => sum + file.additions, 0);
  const deletions = fromGit ? git.reduce((sum, file) => sum + (file.deletions ?? 0), 0) : edited.reduce((sum, file) => sum + file.deletions, 0);
  return (
    <Tip label={[t("changes.pill", { n: count }), conflicts ? t("changes.status.conflicted") : null, changesShortcut].filter(Boolean).join(" · ")}>
      <Button
        size="xs"
        variant="ghost-muted"
        aria-pressed={active}
        className={cn("tabular-nums", active && "bg-accent text-foreground", conflicts && "text-destructive-foreground")}
        onClick={actions.toggleChangesDrawer}
      >
        <FileDiffIcon />
        <span>{count}</span>
        {additions + deletions > 0 ? (
          <span className="font-mono text-[11px] max-sm:hidden">
            <span className="text-diff-addition-foreground">+{additions}</span> <span className="text-diff-deletion-foreground">−{deletions}</span>
          </span>
        ) : null}
      </Button>
    </Tip>
  );
}

function OpenMenu({ cwd }: { cwd: string }) {
  const t = useT();
  return (
    <Menu>
      <Tip label={t("open.menu")}>
        <MenuTrigger render={<Button size="icon-sm" variant="ghost" aria-label={t("open.menu")} />}>
          <SquareArrowOutUpRightIcon />
        </MenuTrigger>
      </Tip>
      <MenuPopup align="end" className="w-52">
        <MenuItem onClick={() => void actions.openExternal(cwd, "editor")}>
          <CodeIcon />
          {t("open.editor")}
        </MenuItem>
        <MenuItem onClick={() => void actions.openExternal(cwd, "terminal")}>
          <SquareTerminalIcon />
          {t("open.terminal")}
        </MenuItem>
        <MenuItem onClick={() => void actions.openExternal(cwd, "folder")}>
          <FolderOpenIcon />
          {t("open.folder")}
        </MenuItem>
      </MenuPopup>
    </Menu>
  );
}

function ThreadHeader({ thread, threadId }: { thread: OpenThread | undefined; threadId: string }) {
  const t = useT();
  const rawLogShortcut = formatShortcut(useBinding("rawLog"));
  const summary = useStore((s) => s.threads[threadId] ?? s.open[threadId]?.summary)!;
  const agent = useStore((s) => s.agents.find((a) => a.id === summary.agentId));
  const home = useStore((s) => s.app?.homeDir);
  const app = useStore((s) => s.app);
  const projects = useStore((s) => s.projects);
  const parent = useStore((s) => (summary.parent ? s.threads[summary.parent.threadId] : undefined));
  const local = useIsLocalDesktop();
  const attaching = useStore((s) => !!s.attaching[threadId]);
  const [editing, setEditing] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const drag = useWindowDragProps();
  const integrated = useIntegratedTitleBar();
  const drawerOpen = useStore((s) => Boolean(s.rightDrawer));
  // Keeps part of the bar draggable beside a long title; an open drawer's header does that itself.
  const grip = integrated && !drawerOpen;
  const chromeClass = useHeaderChromeClass("main");
  const cwd = summary.cwd?.trim() ? summary.cwd : null;
  const quickChat = isQuickChatFolder(cwd, projects, app);
  const branch = useStore((s) => (cwd && !quickChat ? s.gitStatus[cwd]?.branch : null));
  const worktrees = useStore((s) => (cwd && !quickChat ? s.worktrees[cwd] : undefined));
  const currentWorktree = worktrees?.isRepo ? worktrees.worktrees.find((w) => w.isCurrent && !w.isMain) : undefined;
  const idle = summary.status === "idle" || summary.status === "error";
  const forking = useStore((s) => threadId in s.forking);
  const modelOption = thread?.options.find((option) => option.category === "model");
  const model =
    (modelOption && prepare(modelOption, t).find((choice) => choice.value === modelOption.currentValue)?.label) ??
    (summary.model && recordedLabel(modelOption, summary.model, t));
  const source = summary.source !== "verre" ? t("thread.from", { source: sourceLabel(summary, agent?.name, t) }) : null;
  const place = cwd ? (quickChat ? t("sidebar.quickChats") : projectLabel(projects, (currentWorktree && worktrees?.mainRoot) || cwd)) : null;
  const fork = summary.forkedFrom;
  const forkSource = useStore((s) => {
    const source = fork && s.threads[fork.threadId];
    return source ? threadLabel(source) : fork?.title;
  });

  useEffect(() => {
    if (cwd && !quickChat && idle) {
      void actions.refreshGitStatus(cwd);
      void actions.refreshWorktrees(cwd);
    }
  }, [cwd, quickChat, idle]);

  const where = (
    <span className="flex flex-col gap-0.5 text-xs">
      <span className="flex items-center gap-1.5 font-medium">
        <span>{agent?.name ?? summary.agentId}</span>
        {model ? <span className="text-muted-foreground">· {model}</span> : null}
      </span>
      {branch ? (
        <span className="flex items-center gap-1 text-muted-foreground">
          <GitBranchIcon className="size-3 shrink-0" />
          <span className="font-mono text-[11px]">{branch}</span>
          {currentWorktree ? <span>· {t("worktree.badge")}</span> : null}
        </span>
      ) : null}
      {currentWorktree && worktrees ? (
        <span className="flex items-center gap-1 text-muted-foreground">
          <FolderGit2Icon className="size-3 shrink-0" />
          <span>{t("worktree.mainRepo", { path: tildePath(worktrees.mainRoot, home) })}</span>
        </span>
      ) : null}
      {cwd ? <span className="font-mono text-[11px] break-all text-muted-foreground">{tildePath(cwd, home)}</span> : null}
      {source ? <span className="text-muted-foreground">{source}</span> : null}
    </span>
  );

  return (
    <header {...(editing ? undefined : drag)} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", chromeClass)}>
      <MobileSidebarButton />
      <div className="flex min-w-0 flex-1 items-center gap-1.5">
        <Tip label={where}>
          <button
            type="button"
            aria-label={agent?.name ?? summary.agentId}
            className="inline-flex min-w-0 shrink cursor-default items-center gap-1.5 rounded-sm text-sm text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
          >
            <AgentIcon agentId={summary.agentId} className="size-3.5 shrink-0" />
            {attaching && !editing ? (
              <Spinner className="size-3 shrink-0" aria-label={t("thread.attaching")} />
            ) : summary.live && !editing ? (
              <span className="size-1.5 shrink-0 rounded-full bg-success" aria-label={t("thread.live")} />
            ) : null}
            {place ? <span className="max-w-36 truncate" title={place}>{place}</span> : null}
            {/* A worktree is a branch of its project; its folder is in the tooltip. */}
            {currentWorktree && branch ? <span className="max-w-36 truncate max-sm:hidden">· {branch}</span> : null}
          </button>
        </Tip>
        {place ? <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/45" /> : null}
        {summary.parent ? (
          <>
            <button
              type="button"
              onClick={() => actions.navigate({ view: "thread", threadId: summary.parent!.threadId })}
              className="inline-flex min-w-0 max-w-44 shrink cursor-pointer items-center gap-1 rounded-sm text-sm text-muted-foreground hover:text-foreground"
              title={t("thread.openParent")}
            >
              {parent ? <AgentIcon agentId={parent.agentId} className="size-3.5 shrink-0" /> : <CornerLeftUpIcon className="size-3.5 shrink-0" />}
              <span className="truncate">{parent ? threadLabel(parent) : t("thread.parent")}</span>
            </button>
            <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/45" />
          </>
        ) : null}
        <div className="flex min-w-0 flex-1 items-center gap-1.5">
          <InlineTitle threadId={threadId} title={threadLabel(summary)} editing={editing} onEditingChange={setEditing} />
          {summary.pinned && !editing ? <PinIcon className="size-3 shrink-0 text-muted-foreground/70" aria-label={t("thread.pinned")} /> : null}
          {fork && forkSource !== undefined && !editing ? (
            <button
              type="button"
              data-no-drag
              onClick={() => actions.navigate({ view: "thread", threadId: fork.threadId })}
              title={t("thread.forkedFrom", { title: forkSource })}
              className="inline-flex min-w-4 max-w-56 shrink-2 cursor-pointer items-center gap-1 rounded-sm text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
            >
              <GitForkIcon className="size-3 shrink-0" />
              <span className="truncate">{t("thread.forkedFrom", { title: forkSource })}</span>
            </button>
          ) : null}
        </div>
      </div>
      {grip ? <div aria-hidden className="w-16 min-w-0 shrink self-stretch" /> : null}
      <div className="flex shrink-0 items-center gap-1">
        {!summary.resumable ? (
          <Tip label={t("thread.readOnlyHint", { agent: agent?.name ?? summary.agentId })}>
            <Badge variant="warning" data-no-drag>
              <LockIcon />
              <span className="max-sm:hidden">{t("thread.readOnly")}</span>
            </Badge>
          </Tip>
        ) : null}
        {summary.archived ? <Badge variant="secondary">{t("sidebar.archived")}</Badge> : null}
        <SidePill threadId={threadId} />
        <SubSessionsPill summary={summary} />
        <ChangesPill threadId={threadId} cwd={cwd} />
        {local && cwd ? <OpenMenu cwd={cwd} /> : null}
        <Menu>
          <MenuTrigger render={<Button size="icon-sm" variant="ghost" aria-label={t("thread.more")} />}>
            <MoreHorizontalIcon />
          </MenuTrigger>
          <MenuPopup align="end" className="w-64">
            <MenuItem onClick={() => setEditing(true)}>
              <PencilIcon />
              {t("thread.rename")}
            </MenuItem>
            <MenuItem onClick={() => void actions.updateThread(threadId, { pinned: !summary.pinned })}>
              {summary.pinned ? <PinOffIcon /> : <PinIcon />}
              {summary.pinned ? t("thread.unpin") : t("thread.pin")}
            </MenuItem>
            <ThreadUnreadMenuItem thread={summary} />
            <MenuItem onClick={() => toggleThreadArchive(summary, t)}>
              {summary.archived ? <ArchiveRestoreIcon /> : <ArchiveIcon />}
              {summary.archived ? t("thread.unarchive") : t("thread.archive")}
            </MenuItem>
            <ThreadResumeMenuItem thread={summary} cwd={cwd} />
            {agent?.capabilities.fork.whole && summary.resumable ? (
              <MenuItem disabled={!idle || forking} onClick={() => void actions.forkThread(threadId)}>
                <GitForkIcon />
                {t("thread.fork")}
              </MenuItem>
            ) : null}
            <MenuItem onClick={actions.openRawDrawer}>
              <ScrollTextIcon />
              {t("thread.rawLog")}
              {rawLogShortcut ? <kbd className="ms-auto font-sans text-xs text-muted-foreground">{rawLogShortcut}</kbd> : null}
            </MenuItem>
            {parent ? (
              <MenuItem onClick={() => actions.navigate({ view: "thread", threadId: parent.id })}>
                <CornerLeftUpIcon />
                <span className="min-w-0 truncate">{t("thread.openParent")}</span>
              </MenuItem>
            ) : null}
            <MenuSeparator />
            {thread && thread.items.length > 0 ? (
              <>
                <ThreadCopyMarkdownMenuItem thread={summary} />
                <MenuItem
                  onClick={() => {
                    void exportThreadAsMarkdown(summary, agent?.name ?? summary.agentId).catch((error) => toast.error(errorMessage(error)));
                  }}
                >
                  <DownloadIcon />
                  {t("thread.exportMarkdown")}
                </MenuItem>
                <MenuSeparator />
              </>
            ) : null}
            <MenuItem onClick={() => void copyText(summary.nativeId).then(() => toast.success(t("common.copied")))}>
              <CopyIcon />
              {t("thread.copyId")}
            </MenuItem>
            {cwd ? (
              <MenuItem onClick={() => void copyText(cwd).then(() => toast.success(t("common.copied")))}>
                <CopyIcon />
                {t("open.copyPath")}
              </MenuItem>
            ) : null}
            <ThreadToolRequestMenuItems thread={summary} />
            <ThreadConnectionMenuItem thread={summary} />
            <ThreadDeleteMenuItem thread={summary} onDelete={() => setDeleting(true)} />
            {cwd || source ? (
              <>
                <MenuSeparator />
                <div className="flex flex-col gap-0.5 px-2 py-1.5 text-xs text-muted-foreground">
                  {source ? <span>{source}</span> : null}
                  {cwd ? <span className="font-mono text-[11px] break-all text-muted-foreground/80">{tildePath(cwd, home)}</span> : null}
                </div>
              </>
            ) : null}
          </MenuPopup>
        </Menu>
      </div>
      {deleting ? <DeleteThreadDialog thread={summary} onOpenChange={setDeleting} /> : null}
    </header>
  );
}

function ThreadComposer({ thread }: { thread: OpenThread }) {
  const t = useT();
  const summary = useStore((s) => s.threads[thread.summary.id] ?? thread.summary);
  const agent = useStore((s) => s.agents.find((a) => a.id === summary.agentId));
  const app = useStore((s) => s.app);
  const projects = useStore((s) => s.projects);
  const bypassMemoryScope = usePrefs((s) => s.bypassMemoryScope);
  const agentName = agent?.name ?? summary.agentId;
  const running = summary.status === "running" || summary.status === "awaiting_input";
  const stopping = useStore((s) => s.stopping[thread.summary.id]);
  const [signIn, setSignIn] = useState(false);
  const sideQuestion = useStore((s) => canAskSide(s, thread.summary.id)) && !thread.commands.some((command) => command.name === "btw");
  const commands = useMemo(
    () => (sideQuestion ? [...thread.commands, { name: "btw", description: t("side.command"), inputHint: null }] : thread.commands),
    [sideQuestion, thread.commands, t],
  );
  const gone = useAgentGone(summary.agentId);
  const canManageHost = useCanManageHost();
  const goneText = !gone || !summary.resumable ? null : gone === "off" ? t("thread.agentOff", { agent: agentName }) : t("thread.agentGone");
  const needsSignIn = agent && (signIn || agent.auth.state === "required");
  const realProjectCwd =
    summary.cwd && !isScratchOrTempPath(summary.cwd) && !isQuickChatFolder(summary.cwd, projects, app) ? summary.cwd : null;
  return (
    <>
    {goneText ? (
      <div className="mx-auto mb-3 flex w-full max-w-(--chat-box-max-width) items-center gap-3 rounded-xl border bg-muted/40 px-3 py-2 text-sm text-muted-foreground">
        <span className="min-w-0 flex-1">{goneText}</span>
        {gone === "off" && canManageHost ? (
          <Button size="sm" variant="outline" onClick={() => void actions.updateSettings({ agents: { [summary.agentId]: { enabled: true } } })}>
            {t("thread.agentTurnOn")}
          </Button>
        ) : null}
      </div>
    ) : needsSignIn ? <SignInCard agent={agent} onDone={() => setSignIn(false)} /> : null}
    <Composer
      draftKey={summary.id}
      agentName={agentName}
      cwd={summary.cwd}
      options={thread.options}
      commands={commands}
      queue={thread.queue}
      steering={thread.steering}
      onCancelQueued={(queueId) => void actions.cancelQueued(summary.id, queueId)}
      onSendQueued={() => void actions.sendQueued(summary.id)}
      onOptionChange={(optionId, value) => {
        const option = thread.options.find((entry) => entry.id === optionId);
        void actions.setOption(summary.id, optionId, value).then((applied) => {
          if (!option || !applied) return;
          const activeModel =
            option.category === "model" ? value : thread.options.find((entry) => entry.category === "model")?.currentValue;
          rememberAgentOption(summary.agentId, realProjectCwd, option, value, undefined, activeModel, bypassMemoryScope);
        });
      }}
      onSideQuestion={sideQuestion ? (question) => {
        actions.openSideDrawer();
        return !question || actions.askSide(summary.id, question);
      } : undefined}
      onSubmit={(content) =>
        actions.send(summary.id, content).catch((error: unknown) => {
          if (needsAuth(error)) setSignIn(true);
          throw error;
        })
      }
      onStop={() => void actions.interrupt(summary.id)}
      sendBlocked={goneText}
      stopping={stopping}
      running={running}
      midTurnInput={agent?.capabilities.midTurnInput}
      imageInput={agent?.capabilities.imageInput ?? false}
      readOnly={!summary.resumable}
      placeholder={summary.resumable ? t("composer.placeholder", { agent: agentName }) : t("composer.readOnly")}
      usage={thread.usage}
      agent={agent}
      autoFocus
      below={summary.autoAllow ? <AutoAllowBadge thread={summary} /> : undefined}
    />
    </>
  );
}

function needsAuth(error: unknown) {
  return error instanceof RpcFailure && (error.code === "auth_required" || /authenticat/i.test(error.message));
}
