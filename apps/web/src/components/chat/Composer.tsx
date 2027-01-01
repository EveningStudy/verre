import { AlertTriangleIcon, AppWindowIcon, InfoIcon, FileIcon, ImagePlusIcon, PlusIcon, PuzzleIcon, SlashIcon, SlidersHorizontalIcon, SparklesIcon, XIcon } from "lucide-react";
import { Fragment, type ReactNode, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { client } from "~/api/client";
import { hostId } from "~/api/hosts";
import { useHostName } from "~/state/hosts";
import type { AgentInfo, ConfigOption, ContentBlock, MentionKind, MentionTarget, QueuedMessage, SlashCommand, ThreadUsage } from "~/api/types";
import { useT } from "~/i18n";
import { extractContextTerms } from "~/lib/audioRecorder";
import { basename, type ContextLevel, contextLevel, formatTokens } from "~/lib/format";
import { getDesktopChrome, listenFileDrops, pickSystemFiles, readClipboardImage } from "~/lib/desktopChrome";
import { sendsMessage } from "~/lib/keyboard";
import { changedRange, insertBlock, nearestIndex } from "~/lib/quote";
import { cn } from "~/lib/utils";
import { usePrefs } from "~/state/prefs";
import type { DraftAttachment } from "~/state/draftStorage";
import { actions, emptyDraft, isSending, nextAttachmentId, shownOutgoing, useStore } from "~/state/store";
import { addAttachment, AttachmentError, IMAGE_TYPES, MAX_IMAGE_BYTES, MAX_MESSAGE_IMAGE_BYTES, removeAttachment } from "~/api/attachments";
import { errorMessage, toast } from "~/state/toast";
import { Menu, MenuItem, MenuItemHint, MenuPopup, MenuTrigger, Popover, PopoverPopup, PopoverTrigger, Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { OptionPicker, composerControlClass } from "./OptionPicker";
import { isDangerChoice, optionText } from "./optionChoices";
import { RateLimitBadge, type UsageTone, rateLimitSource, usageChipClass, usageValueClass } from "./RateLimits";
import { type TranscriptSpan, VoiceButton, type VoiceHandle } from "./VoiceButton";
import { useComposerFit } from "./composerFit";
import { threadLeavingCommand, unlistedCommand } from "./slashCommand";

/** The question behind `/btw`, or null for any other message. */
function sideQuestionOf(text: string) {
  return /^\/btw(?=\s|$)\s*([\s\S]*)$/.exec(text.trim())?.[1] ?? null;
}

/** `@` offers files and the agent's own mention targets, such as Codex skills. */
type Trigger = { kind: "mention" | "command"; query: string; start: number; end: number };

/** Scripts written without spaces between words, so a mention may follow a character directly. */
const UNSPACED = /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}\p{Script=Thai}\p{Script=Lao}\p{Script=Khmer}\p{Script=Myanmar}]/u;

/** Whether an `@` after this character starts a mention rather than continuing an address or a path. */
function startsMention(previous: string | undefined) {
  if (!previous || /[\s([{"']/.test(previous) || UNSPACED.test(previous)) return true;
  return previous > "\u007f" && !/[\p{L}\p{N}\p{M}]/u.test(previous);
}

export function findTrigger(text: string, caret: number): Trigger | null {
  const before = text.slice(0, caret);
  const command = /^\/(\S*)$/.exec(before);
  if (command) return { kind: "command", query: command[1]!, start: 0, end: caret };
  const mention = /@([^\s@]*)$/.exec(before);
  if (mention && startsMention([...before.slice(0, mention.index)].at(-1))) return { kind: "mention", query: mention[1]!, start: mention.index, end: caret };
  return null;
}

/** Whether a path still matches the query, so results of an earlier query never offer a wrong row. */
function stillMatches(path: string, query: string) {
  const lower = path.toLowerCase().replaceAll("\\", "/");
  let position = 0;
  for (const char of query.toLowerCase().replaceAll("\\", "/")) {
    position = lower.indexOf(char, position);
    if (position < 0) return false;
    position += char.length;
  }
  return true;
}

type Suggestion = { key: string; kind: "command" | "file" | MentionKind; label: string; detail: string; insert: string; path?: string };

const targetCache = new Map<string, { at: number; targets: Promise<MentionTarget[]> }>();

function mentionTargets(agentId: string, cwd: string): Promise<MentionTarget[]> {
  const key = `${agentId}\n${cwd}`;
  for (const [entry, value] of targetCache) if (Date.now() - value.at >= 30_000) targetCache.delete(entry);
  const cached = targetCache.get(key);
  if (cached) return cached.targets;
  const targets: Promise<MentionTarget[]> = client()
    .request("agents.mentions", { agentId, cwd })
    .then((result) => result.targets)
    .catch(() => {
      if (targetCache.get(key)?.targets === targets) targetCache.delete(key);
      return [];
    });
  targetCache.set(key, { at: Date.now(), targets });
  return targets;
}

function rankTargets(targets: MentionTarget[], query: string, limit: number) {
  return targets
    .map((target) => {
      const name = target.name.toLowerCase();
      const at = name.indexOf(query);
      return { target, rank: at < 0 ? -1 : at === 0 || name.includes(`:${query}`) ? 0 : 1 + at };
    })
    .filter((hit) => hit.rank >= 0)
    .sort((a, b) => a.rank - b.rank || a.target.name.localeCompare(b.target.name))
    .slice(0, limit)
    .map((hit) => hit.target);
}

const IMAGE_NAME = /\.(png|jpe?g|gif|webp)$/i;

function isImageFile(file: File) {
  return file.type.startsWith("image/") || (file.type === "" && IMAGE_NAME.test(file.name));
}

/** Orders composer options into fixed canonical slots across every agent:
 * model -> thinking level -> primary mode -> approval policy -> active danger. Remaining options go to overflow. */
function dangerActive(option: ConfigOption) {
  return option.choices.some((choice) => choice.value === option.currentValue && isDangerChoice(option, choice));
}

export function partitionOptions(options: ConfigOption[]) {
  const selectable = options.filter((option) => option.choices.length > 0);
  const primary: ConfigOption[] = [];
  const seen = new Set<string>();
  const push = (option: ConfigOption | undefined) => {
    if (!option || seen.has(option.id)) return;
    seen.add(option.id);
    primary.push(option);
  };
  const modes = selectable.filter((option) => option.category === "mode");
  const primaryMode = modes.find((option) => /permission|sandbox/i.test(option.id)) ?? modes[0];
  const approvalMode = modes.find((option) => option.id === "approvalPolicy" && option.id !== primaryMode?.id);

  push(selectable.find((option) => option.category === "model"));
  push(selectable.find((option) => option.category === "thought_level"));
  push(primaryMode);
  push(approvalMode);
  for (const option of selectable) {
    if (dangerActive(option)) push(option);
  }

  const remaining = selectable.filter((option) => !seen.has(option.id));
  return {
    primary,
    extra: [
      ...remaining.filter((option) => option.category === "mode"),
      ...remaining.filter((option) => option.category !== "mode"),
    ],
  };
}

/** Mounted composers by draft key; the newest one for a key takes inserted blocks. */
const blockInserters = new Map<string, ((block: string) => void)[]>();

/** Puts a block such as a quote into a composer at its caret and focuses it, or at the end of the
 * stored draft when that composer is not on screen. */
export function insertComposerBlock(draftKey: string, block: string) {
  const insert = blockInserters.get(draftKey)?.at(-1);
  if (insert) {
    insert(block);
    return;
  }
  actions.updateDraft(draftKey, (current) => ({
    ...current,
    text: insertBlock(current.text, current.text.length, current.text.length, block).text,
  }));
}

const PENDING_FOCUS_TTL_MS = 5_000;
let pendingFocus: { key: string; expiresAt: number } | null = null;

/** The conversation the keyboard was last handed to, so coming to another one takes it over. */
let enteredKey: string | null = null;

/** Whether the page has a real keyboard, so focusing a text field opens none over the page. */
export function hasKeyboard() {
  return matchMedia("(pointer: fine)").matches;
}

/** Focuses the composer for `draftKey` once mounted, placing the caret at the end. */
export function focusComposer(draftKey: string) {
  pendingFocus = { key: draftKey, expiresAt: Date.now() + PENDING_FOCUS_TTL_MS };
  requestAnimationFrame(() => {
    if (!pendingFocus || pendingFocus.key !== draftKey || Date.now() > pendingFocus.expiresAt) return;
    const area = document.querySelector<HTMLTextAreaElement>(`textarea[data-composer="${CSS.escape(draftKey)}"]`);
    if (area && !area.readOnly) {
      pendingFocus = null;
      area.focus();
      area.setSelectionRange(area.value.length, area.value.length);
    }
  });
}

/** Appends a `@path` file mention to a thread composer and focuses it. */
export function mentionComposerPath(draftKey: string, path: string) {
  actions.updateDraft(draftKey, (current) => {
    const separator = current.text === "" || /\s$/.test(current.text) ? "" : " ";
    return {
      ...current,
      text: `${current.text}${separator}@${path} `,
      mentioned: current.mentioned.includes(path) ? current.mentioned : [...current.mentioned, path],
    };
  });
  focusComposer(draftKey);
}

export interface ComposerProps {
  draftKey: string;
  agentName: string;
  cwd: string | null;
  options: ConfigOption[];
  defaultOptions?: Record<string, string>;
  commands: SlashCommand[];
  onOptionChange: (optionId: string, value: string) => void;
  onSubmit: (content: ContentBlock[]) => Promise<void>;
  /** Takes `/btw` messages, which never become part of the conversation. */
  onSideQuestion?: (question: string) => boolean;
  onStop?: () => void;
  /** Asked to stop; "stuck" once stopping again would end the agent's process. */
  stopping?: "asked" | "stuck";
  queue?: QueuedMessage[];
  /** Taken by the agent into the running turn and not read yet. */
  steering?: QueuedMessage[];
  onCancelQueued?: (queueId: string) => void;
  onSendQueued?: () => void;
  running?: boolean;
  midTurnInput?: boolean;
  imageInput: boolean;
  readOnly?: boolean;
  sendBlocked?: string | null;
  placeholder: string;
  leading?: ReactNode;
  below?: ReactNode;
  usage?: ThreadUsage | null;
  /** Supplies the stored rate-limit snapshot and routing provider when the thread has no live data. */
  agent?: AgentInfo | null;
  autoFocus?: boolean;
}

export function Composer(props: ComposerProps) {
  const t = useT();
  const host = useHostName();
  const { text: draft, attachments } = useStore((s) => s.drafts[props.draftKey] ?? emptyDraft);
  const [trigger, setTrigger] = useState<Trigger | null>(null);
  const [highlightKey, setHighlightKey] = useState<string | null>(null);
  const [files, setFiles] = useState<{ cwd: string; paths: string[] }>({ cwd: "", paths: [] });
  const fileRequest = useRef(0);
  const [targets, setTargets] = useState<{ key: string; list: MentionTarget[] }>({ key: "", list: [] });
  const sending = useStore((s) => isSending(s, props.draftKey));
  const cancellable = useStore((s) => s.connection === "open" && isSending(s, props.draftKey) && !!shownOutgoing(s, props.draftKey));
  const [dragging, setDragging] = useState(false);
  const voiceRef = useRef<VoiceHandle>(null);
  const awaitingVoice = useRef(false);
  const [dictating, setDictating] = useState(false);
  const [sendsAfterVoice, setSendsAfterVoice] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const caretRef = useRef<{ draftKey: string; start: number; end: number } | null>(null);

  const setDraft = (text: string) => actions.updateDraft(props.draftKey, (current) => ({ ...current, text }));
  /** Attaches the images that still fit in one message and returns the ones that do not. */
  const appendAttachments = <T extends Omit<DraftAttachment, "id">>(images: T[]) => {
    let total = (useStore.getState().drafts[props.draftKey]?.attachments ?? []).reduce((sum, image) => sum + image.size, 0);
    const added: DraftAttachment[] = [];
    const rejected: T[] = [];
    for (const image of images) {
      if (image.size > MAX_IMAGE_BYTES || total + image.size > MAX_MESSAGE_IMAGE_BYTES) {
        rejected.push(image);
        continue;
      }
      total += image.size;
      added.push({ ...image, id: nextAttachmentId() });
    }
    if (added.length) {
      actions.updateDraft(props.draftKey, (current) => ({ ...current, attachments: [...current.attachments, ...added] }));
      actions.uploadAttachments(added);
    }
    return rejected;
  };

  const connection = useStore((s) => s.connection);
  useEffect(() => {
    for (const attachment of attachments) void actions.loadAttachment(attachment);
  }, [attachments, connection]);

  useEffect(() => {
    caretRef.current = null;
  }, [props.draftKey]);

  /** The box while it shows this draft. A transcript may arrive after the user moved on. */
  const ownArea = () => {
    const area = textareaRef.current;
    return area?.dataset["composer"] === props.draftKey ? area : null;
  };
  /** The live selection while the box has focus, else the one it had last, else the end. */
  const caretIn = (current: string) => {
    const area = ownArea();
    if (area && document.activeElement === area) return { start: area.selectionStart, end: area.selectionEnd };
    const remembered = caretRef.current?.draftKey === props.draftKey ? caretRef.current : null;
    const start = Math.min(current.length, remembered?.start ?? current.length);
    return { start, end: Math.min(current.length, Math.max(start, remembered?.end ?? start)) };
  };

  const placeCaret = (caret: number) => {
    caretRef.current = { draftKey: props.draftKey, start: caret, end: caret };
    requestAnimationFrame(() => {
      const area = ownArea();
      if (area && document.activeElement === area) area.setSelectionRange(caret, caret);
    });
  };

  /** Changes the text through the browser's own editing where it can, so undo goes back over it. */
  const editDraft = (next: string, caret: number) => {
    const area = ownArea();
    if (area && document.activeElement === area && !area.readOnly && area.value !== next) {
      const change = changedRange(area.value, next);
      area.setSelectionRange(change.start, change.end);
      document.execCommand(change.text ? "insertText" : "delete", false, change.text);
    }
    setDraft(next);
    placeCaret(caret);
  };

  const insertBlockAtCaret = (block: string) => {
    const current = useStore.getState().drafts[props.draftKey]?.text ?? "";
    const { start, end } = caretIn(current);
    const { text, caret } = insertBlock(current, start, end, block);
    const area = textareaRef.current;
    if (!area?.readOnly) area?.focus({ preventScroll: true });
    editDraft(text, caret);
  };
  const insertBlockRef = useRef(insertBlockAtCaret);
  insertBlockRef.current = insertBlockAtCaret;

  useEffect(() => {
    const key = props.draftKey;
    const insert = (block: string) => insertBlockRef.current(block);
    blockInserters.set(key, [...(blockInserters.get(key) ?? []), insert]);
    return () => {
      const rest = (blockInserters.get(key) ?? []).filter((entry) => entry !== insert);
      if (rest.length) blockInserters.set(key, rest);
      else blockInserters.delete(key);
    };
  }, [props.draftKey]);

  const voiceContextTerms = useMemo(
    () => extractContextTerms(props.cwd, props.agentName),
    [props.cwd, props.agentName],
  );

  const insertTranscript = (spoken: string, previous?: TranscriptSpan): TranscriptSpan | null => {
    const current = useStore.getState().drafts[props.draftKey]?.text ?? "";
    if (previous) {
      const at = nearestIndex(current, previous.text, previous.start);
      if (at < 0) return null;
      editDraft(current.slice(0, at) + spoken + current.slice(at + previous.text.length), at + spoken.length);
      return { start: at, text: spoken };
    }
    const { start, end } = caretIn(current);
    const before = current.slice(0, start);
    const after = current.slice(end);
    const needLeadSpace = before.length > 0 && /[A-Za-z0-9.,!?;:]$/.test(before) && /^[A-Za-z0-9]/.test(spoken);
    const needTrailSpace = after.length > 0 && /[A-Za-z0-9]$/.test(spoken) && /^[A-Za-z0-9]/.test(after);
    const inserted = `${needLeadSpace ? " " : ""}${spoken}${needTrailSpace ? " " : ""}`;
    editDraft(before + inserted + after, start + inserted.length);
    return { start: start + (needLeadSpace ? 1 : 0), text: spoken };
  };

  useLayoutEffect(() => {
    const area = textareaRef.current;
    if (!area) return;
    const parent = area.parentElement;
    const prevMin = parent?.style.minHeight ?? "";
    if (parent && parent.offsetHeight > 0) parent.style.minHeight = `${parent.offsetHeight}px`;
    area.style.height = "0px";
    area.style.height = `${area.scrollHeight}px`;
    if (parent) parent.style.minHeight = prevMin;
  }, [draft]);

  useEffect(() => {
    if (pendingFocus?.key === props.draftKey && !props.readOnly) {
      if (Date.now() > pendingFocus.expiresAt) {
        pendingFocus = null;
      } else {
        const key = props.draftKey;
        const frame = requestAnimationFrame(() => {
          if (!pendingFocus || pendingFocus.key !== key || Date.now() > pendingFocus.expiresAt) return;
          const area = textareaRef.current;
          if (area && !area.readOnly) {
            pendingFocus = null;
            area.focus();
            area.setSelectionRange(area.value.length, area.value.length);
          }
        });
        return () => cancelAnimationFrame(frame);
      }
    }
    if (!props.autoFocus) return;
    // Coming from the sidebar leaves the focus on the row or button that was pressed.
    const active = document.activeElement;
    const entered = enteredKey !== props.draftKey && !active?.closest("input, textarea, select, [contenteditable='true'], [role='dialog'], [role='menu']");
    enteredKey = props.draftKey;
    if ((entered || !active || active === document.body) && hasKeyboard()) textareaRef.current?.focus();
  }, [props.autoFocus, props.draftKey, props.readOnly]);

  useEffect(() => {
    if (trigger?.kind !== "mention" || !props.cwd) return;
    const cwd = props.cwd;
    const handle = setTimeout(() => {
      const request = ++fileRequest.current;
      client()
        .request("fs.find", { cwd, query: trigger.query, limit: 30 })
        .then((result) => result.paths)
        .catch((): string[] => [])
        .then((paths) => {
          if (fileRequest.current === request) setFiles({ cwd, paths });
        });
    }, 80);
    return () => clearTimeout(handle);
  }, [trigger?.kind, trigger?.query, props.cwd]);

  const agentId = props.agent?.id ?? null;
  const canTarget = !!agentId && !!props.agent?.capabilities.mentionTargets && !!props.cwd && !props.readOnly;
  const targetKey = canTarget ? `${agentId}\n${props.cwd}` : "";
  const targetsOpen = canTarget && trigger?.kind === "mention";
  useEffect(() => {
    if (!targetsOpen || !agentId || !props.cwd) return;
    let current = true;
    const key = `${agentId}\n${props.cwd}`;
    void mentionTargets(agentId, props.cwd).then((list) => {
      if (current) setTargets({ key, list });
    });
    return () => {
      current = false;
    };
  }, [targetsOpen, agentId, props.cwd]);

  const suggestions = useMemo((): Suggestion[] => {
    if (!trigger) return [];
    if (trigger.kind === "command") {
      const query = trigger.query.toLowerCase();
      return props.commands
        .filter((command) => !command.leavesThread && command.name.toLowerCase().includes(query))
        .map((command) => ({
          key: `command:${command.name}`,
          kind: "command",
          label: `/${command.name}`,
          detail: command.description ?? command.inputHint ?? "",
          insert: `/${command.name} `,
        }));
    }
    const query = trigger.query.toLowerCase();
    const available = targets.key === targetKey ? targets.list : [];
    const skills = rankTargets(available, query, query ? 30 : 6).map(
      (target): Suggestion => ({
        key: `${target.kind}:${target.insert}`,
        kind: target.kind,
        label: target.name,
        detail: target.description ?? "",
        insert: `${target.insert} `,
      }),
    );
    const mentionOrder: Record<MentionKind, number> = { skill: 0, plugin: 1, app: 2 };
    return [
      ...skills.sort((a, b) => mentionOrder[a.kind as MentionKind] - mentionOrder[b.kind as MentionKind]),
      ...(files.cwd === props.cwd ? files.paths.filter((path) => stillMatches(path, trigger.query)) : []).map(
        (path): Suggestion => ({ key: `file:${path}`, kind: "file", label: basename(path), detail: path, insert: `@${path} `, path }),
      ),
    ];
  }, [trigger, props.commands, files, props.cwd, targets, targetKey]);
  const highlight = Math.max(0, suggestions.findIndex((suggestion) => suggestion.key === highlightKey));

  const listRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    listRef.current?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
  }, [highlight, suggestions]);

  const updateTrigger = (text: string, caret: number) => {
    const next = findTrigger(text, caret);
    setTrigger(next);
    if (next?.kind !== trigger?.kind || next?.query !== trigger?.query) setHighlightKey(null);
  };

  const accept = (index: number) => {
    const choice = suggestions[index];
    if (!trigger || !choice) return;
    const next = draft.slice(0, trigger.start) + choice.insert + draft.slice(trigger.end);
    const path = choice.path;
    if (path) {
      actions.updateDraft(props.draftKey, (current) => ({
        ...current,
        mentioned: current.mentioned.includes(path) ? current.mentioned : [...current.mentioned, path],
      }));
    }
    textareaRef.current?.focus();
    editDraft(next, trigger.start + choice.insert.length);
    setTrigger(null);
  };

  const openTrigger = (next: string, caret: number) => {
    textareaRef.current?.focus();
    editDraft(next, caret);
    setTrigger(findTrigger(next, caret));
    setHighlightKey(null);
  };

  const startMention = () => {
    const area = textareaRef.current;
    const start = area ? area.selectionStart : draft.length;
    const end = area ? area.selectionEnd : draft.length;
    const before = draft.slice(0, start);
    const insert = before.length > 0 && !/\s$/.test(before) ? " @" : "@";
    openTrigger(before + insert + draft.slice(end), start + insert.length);
  };

  const startCommand = () => {
    const existing = /^\/\S*/.exec(draft)?.[0];
    if (existing) openTrigger(draft, existing.length);
    else openTrigger(`/${draft}`, 1);
  };

  const mentionPaths = (paths: string[]) => {
    if (paths.length === 0) return;
    actions.updateDraft(props.draftKey, (current) => {
      const separator = current.text === "" || /\s$/.test(current.text) ? "" : " ";
      return {
        ...current,
        text: `${current.text}${separator}${paths.map((path) => `@${path}`).join(" ")} `,
        mentioned: [...new Set([...current.mentioned, ...paths])],
      };
    });
    requestAnimationFrame(() => textareaRef.current?.focus());
  };

  const addPaths = async (paths: string[]) => {
    const images = props.imageInput ? paths.filter((path) => IMAGE_NAME.test(path)) : [];
    let tooLarge = false;
    const handled = new Set<string>();
    const added = await Promise.all(
      images.map(async (path) => {
        try {
          const { id, mimeType, sizeBytes } = await addAttachment(path);
          handled.add(path);
          return [{ mimeType, size: sizeBytes, ref: id, url: "" }];
        } catch (error) {
          if (error instanceof AttachmentError && error.reason === "tooLarge") {
            handled.add(path);
            tooLarge = true;
          }
          return [];
        }
      }),
    );
    const rejected = appendAttachments(added.flat());
    for (const { ref } of rejected) void removeAttachment(ref).catch(() => undefined);
    if (tooLarge || rejected.length) toast.error(t("composer.imageTooLarge"));
    const rest = paths.filter((path) => !handled.has(path));
    if (hostId === null) mentionPaths(rest);
    else if (rest.some((path) => !images.includes(path))) toast.info(t("composer.filesOtherHost", { host: host ?? "" }));
    else if (rest.length > 0) toast.error(t("composer.imageUpload"));
  };

  const attach = () => {
    if (getDesktopChrome().chrome === "web") {
      fileInputRef.current?.click();
      return;
    }
    void pickSystemFiles().then((paths) => addPaths(paths));
  };

  const addPathsRef = useRef(addPaths);
  addPathsRef.current = addPaths;
  useEffect(() => {
    if (props.readOnly) return;
    return (
      listenFileDrops((event) => {
        if (event.kind === "drop") {
          setDragging(false);
          void addPathsRef.current(event.paths);
        } else {
          setDragging(event.kind === "over");
        }
      }) ?? undefined
    );
  }, [props.readOnly]);

  const addFiles = (list: FileList | File[]) => {
    if (props.readOnly) return;
    const all = [...list];
    const images = all.filter(isImageFile);
    if (images.length < all.length) toast.info(host ? t("composer.filesOtherHost", { host }) : t("composer.filesNeedDesktop"));
    if (images.length === 0) return;
    if (!props.imageInput) {
      toast.info(t("composer.noImages", { agent: props.agentName }));
      return;
    }
    const supported = images.filter((file) => file.type === "" || IMAGE_TYPES.includes(file.type));
    if (supported.length < images.length) toast.error(t("composer.imageType"));
    const rejected = appendAttachments(supported.map((file) => ({
      mimeType: file.type,
      size: file.size,
      blob: file,
      url: URL.createObjectURL(file),
    })));
    for (const { url } of rejected) URL.revokeObjectURL(url);
    if (rejected.length) toast.error(t("composer.imageTooLarge"));
  };

  const addFilesRef = useRef(addFiles);
  addFilesRef.current = addFiles;

  const hasContent = draft.trim().length > 0 || attachments.length > 0;
  const leavingCommand = props.readOnly ? null : threadLeavingCommand(draft, props.commands);
  const canSend = hasContent && !props.readOnly && !props.sendBlocked && !leavingCommand && !sending;
  const unconfirmed = useStore((s) => !!s.unconfirmedDrafts[props.draftKey]);
  const draftNotice = useStore((s) => s.draftNotices[props.draftKey]);
  const unknownCommand = props.readOnly ? null : unlistedCommand(draft, props.commands, attachments.length);
  const completingCommand = trigger?.kind === "command" && suggestions.length > 0 &&
    !suggestions.some((item) => item.label.toLowerCase() === "/" + unknownCommand?.toLowerCase());

  /** While speech is still being typed out, sending waits for it. Asked again, it goes at once. */
  const submit = () => {
    const voice = voiceRef.current;
    if (!voice?.busy() || awaitingVoice.current) {
      awaitingVoice.current = false;
      setSendsAfterVoice(false);
      submitNow();
      return;
    }
    if (props.sendBlocked || sending) return;
    awaitingVoice.current = true;
    setSendsAfterVoice(true);
    void voice.finish().then((complete) => {
      if (!awaitingVoice.current) return;
      awaitingVoice.current = false;
      setSendsAfterVoice(false);
      if (complete) requestAnimationFrame(() => submitNowRef.current());
    });
  };
  const submitNow = () => {
    if (!canSend) return;
    const question = props.onSideQuestion ? sideQuestionOf(draft) : null;
    if (question !== null && attachments.length > 0) {
      toast.error(t("side.textOnly"));
      return;
    }
    if (caretRef.current?.draftKey === props.draftKey) caretRef.current = { draftKey: props.draftKey, start: 0, end: 0 };
    if (question === null) {
      void actions.sendDraft(props.draftKey, props.onSubmit);
      return;
    }
    if (props.onSideQuestion?.(question)) actions.updateDraft(props.draftKey, () => emptyDraft);
  };

  const submitNowRef = useRef(submitNow);
  submitNowRef.current = submitNow;
  useEffect(() => {
    awaitingVoice.current = false;
    setSendsAfterVoice(false);
  }, [props.draftKey]);

  const { primary, extra } = useMemo(() => partitionOptions(props.options), [props.options]);
  const slotsRef = useRef<HTMLDivElement>(null);
  const probeRef = useRef<HTMLDivElement>(null);
  const fit = useComposerFit(
    slotsRef,
    probeRef,
    primary.map((option) => ({ id: option.id, model: option.category === "model", danger: dangerActive(option) })),
    extra.length > 0,
  );
  const overflow = [...primary.filter((_, index) => fit.hidden.has(index)), ...extra];
  const overflowKey = overflow.map((option) => option.id).join("\n");
  const [moreOpen, setMoreOpen] = useState(false);
  useEffect(() => {
    // A setting that leaves the open menu, such as a mode switched to skip approvals, takes the
    // keyboard focus with it; the message box takes it over, as it does after the add menu.
    if (!moreOpen) return;
    const active = document.activeElement;
    if (overflow.length > 0 && active && active !== document.body) return;
    setMoreOpen(false);
    textareaRef.current?.focus();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [overflowKey]);
  const iconProbe = primary.find((option) => option.category !== "model") ?? primary[0];
  const stop = cancellable
    ? { label: t("composer.cancelSend"), run: () => void actions.cancelSend(props.draftKey) }
    : props.running && props.onStop
      ? {
          label: t(props.stopping === "asked" ? "composer.stopping" : props.stopping ? "composer.forceStop" : "composer.stop"),
          run: props.onStop,
        }
      : null;
  const context = contextLevel(props.usage?.lastTurn);
  const showContext = usePrefs((s) => s.composerShowContext);
  const showLimits = usePrefs((s) => s.composerShowLimits);
  const limits = useMemo(() => rateLimitSource(props.usage, props.agent), [props.usage, props.agent]);
  const contextVisible = showContext && !!context;
  const limitsVisible = showLimits && limits.limits.length > 0;
  const canMention = Boolean(props.cwd) && !props.readOnly;
  const canCommand = props.commands.length > 0 && !props.readOnly;

  const queuedPreview = (content: ContentBlock[]) => {
    const text = content
      .map((block) => (block.type === "text" ? block.text : block.type === "image" ? `[${t("item.image")}]` : `@${block.name ?? block.path}`))
      .join(" ")
      .replace(/\s+/g, " ")
      .trim();
    return text || "…";
  };

  return (
    <div className="mx-auto w-full max-w-(--chat-box-max-width)">
      {unconfirmed && hasContent && !props.readOnly ? (
        <div
          role="alert"
          className="mb-1.5 flex flex-wrap items-center gap-2 rounded-lg border border-warning/40 bg-warning-surface/70 px-2.5 py-1.5 text-xs text-foreground"
        >
          <AlertTriangleIcon className="size-3.5 shrink-0 text-warning-foreground" />
          <span className="min-w-0 flex-1">{t("composer.deliveryUnknown")}</span>
          <button
            type="button"
            disabled={sending || !!props.sendBlocked}
            onClick={() => {
              actions.confirmVerbatimResend(props.draftKey);
              submit();
            }}
            className="shrink-0 cursor-pointer rounded-md border border-border/80 bg-background/80 px-2 py-0.5 font-medium text-foreground transition-colors hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
          >
            {t("composer.resendAnyway")}
          </button>
          <button
            type="button"
            aria-label={t("common.close")}
            onClick={() => actions.dismissUnconfirmedDraft(props.draftKey)}
            className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <XIcon className="size-3" />
          </button>
        </div>
      ) : null}
      {leavingCommand || (unknownCommand && !completingCommand) ? (
        <div role="status" className="mb-1.5 flex items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground">
          <InfoIcon className="size-3.5 shrink-0" />
          <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
            {leavingCommand
              ? t("composer.leavesThread", { command: `/${leavingCommand}` })
              : t("composer.unlistedCommand", { command: `/${unknownCommand}`, agent: props.agentName })}
          </span>
        </div>
      ) : null}
      {draftNotice && !props.readOnly ? (
        <div role="status" className="mb-1.5 flex items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground">
          <InfoIcon className="size-3.5 shrink-0" />
          <span className="min-w-0 flex-1">{t(draftNotice === "notKept" ? "composer.draftNotKept" : "composer.draftImagesLost")}</span>
          <button
            type="button"
            aria-label={t("common.close")}
            onClick={() => actions.dismissDraftNotice(props.draftKey)}
            className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <XIcon className="size-3" />
          </button>
        </div>
      ) : null}
      {props.queue?.length || props.steering?.length ? (
        <div className="mb-1.5 flex max-h-32 flex-col gap-1 overflow-y-auto px-1">
          {props.steering?.map((entry) => (
            <div
              key={entry.id}
              title={t("composer.steeringHint")}
              className="flex shrink-0 items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground"
            >
              <span className="shrink-0 font-medium text-foreground/80">{t("composer.steering")}</span>
              <span className="min-w-0 flex-1 truncate">{queuedPreview(entry.content)}</span>
            </div>
          ))}
          {props.queue && props.queue.length > 4 ? (
            <div className="px-2.5 text-xs text-muted-foreground">{t("composer.queuedCount", { n: props.queue.length })}</div>
          ) : null}
          {props.queue?.map((entry, index) => (
            <div
              key={entry.id}
              className="flex shrink-0 items-center gap-2 rounded-lg border border-border/70 bg-card/75 px-2.5 py-1 text-xs text-muted-foreground"
            >
              <span className="shrink-0 font-medium text-foreground/80">{t(props.running ? "composer.queued" : "composer.queueHeld")}</span>
              <span className="min-w-0 flex-1 truncate">{queuedPreview(entry.content)}</span>
              {index === 0 && !props.running && !props.readOnly && props.onSendQueued ? (
                <button type="button" onClick={props.onSendQueued} className="shrink-0 cursor-pointer rounded-sm px-1 font-medium text-foreground/80 hover:bg-accent hover:text-foreground">
                  {t("composer.sendQueued")}
                </button>
              ) : null}
              {props.onCancelQueued ? (
                <Tip label={t("composer.editQueued")}>
                  <button
                    type="button"
                    aria-label={t("composer.cancelQueued")}
                    onClick={() => props.onCancelQueued?.(entry.id)}
                    className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
                  >
                    <XIcon className="size-3" />
                  </button>
                </Tip>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}
      <div
        className={cn(
          "@container relative isolate w-full rounded-2xl border border-(--composer-outline) bg-card/90 shadow-composer backdrop-blur-[var(--glass-blur)] transition-colors dark:bg-surface-raised/90 dark:shadow-[inset_0_1px_var(--composer-highlight),0_14px_32px_-18px_rgb(0_0_0/75%)]",
          dragging && "border-primary/60 ring-2 ring-primary/20",
        )}
        onDragOver={(event) => {
          if ([...event.dataTransfer.items].some((item) => item.kind === "file")) {
            event.preventDefault();
            setDragging(true);
          }
        }}
        onDragLeave={() => setDragging(false)}
        onDrop={(event) => {
          event.preventDefault();
          setDragging(false);
          void addFiles(event.dataTransfer.files);
        }}
      >
        {trigger && (suggestions.length > 0 || trigger.kind === "mention") ? (
          <div className="dropdown-glass absolute inset-x-0 bottom-full z-20 mb-2 overflow-hidden rounded-xl shadow-[0_16px_40px_-18px_rgb(0_0_0/55%)]">
            <div ref={listRef} className="max-h-64 overflow-y-auto p-1" role="listbox">
              {suggestions.length === 0 ? (
                <>
                  <div className="px-2 pt-1 pb-1 text-xs font-medium text-muted-foreground">{t("composer.files")}</div>
                  <div className="px-2 py-1.5 text-sm text-muted-foreground">{t("composer.noFiles")}</div>
                </>
              ) : (
                suggestions.map((suggestion, index) => (
                  <Fragment key={suggestion.key}>
                    {index === 0 || suggestions[index - 1]!.kind !== suggestion.kind ? (
                      <div role="presentation" className={cn("px-2 pb-1 text-xs font-medium text-muted-foreground", index === 0 ? "pt-1" : "pt-2")}>
                        {suggestion.kind === "command" ? t("composer.commands") : suggestion.kind === "skill" ? t("composer.skills") : suggestion.kind === "plugin" ? t("composer.plugins") : suggestion.kind === "app" ? t("composer.apps") : t("composer.files")}
                      </div>
                    ) : null}
                    <button
                      type="button"
                      role="option"
                      aria-selected={index === highlight}
                      onMouseDown={(event) => event.preventDefault()}
                      onMouseEnter={() => setHighlightKey(suggestion.key)}
                      onClick={() => accept(index)}
                      className={cn("flex w-full min-w-0 items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm", index === highlight && "bg-accent")}
                    >
                      {suggestion.kind === "command" ? (
                        <SlashIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "skill" ? (
                        <SparklesIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "plugin" ? (
                        <PuzzleIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : suggestion.kind === "app" ? (
                        <AppWindowIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : (
                        <FileIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      )}
                      <span className={cn("shrink-0 font-medium", suggestion.kind === "command" && "font-mono text-[13px]")}>{suggestion.label}</span>
                      <span className="min-w-0 truncate text-xs text-muted-foreground">{suggestion.detail}</span>
                    </button>
                  </Fragment>
                ))
              )}
            </div>
          </div>
        ) : null}
        {attachments.length > 0 ? (
          <div className="flex flex-wrap gap-2 px-3 pt-3">
            {attachments.map((attachment) => (
              <div key={attachment.id} className="relative size-16 overflow-hidden rounded-lg border border-border/80 bg-background">
                {attachment.url ? (
                  <button
                    type="button"
                    aria-label={t("image.expand")}
                    aria-busy={!attachment.ref}
                    onClick={() => actions.openLightbox({ src: attachment.url, alt: t("item.image") })}
                    className="block size-full cursor-zoom-in rounded-[inherit] outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
                  >
                    <img src={attachment.url} alt="" className={cn("size-full object-cover", !attachment.ref && "opacity-60")} />
                  </button>
                ) : (
                  <div role="img" aria-label={t("item.image")} className="size-full bg-muted" />
                )}
                <button
                  type="button"
                  aria-label={t("composer.removeAttachment")}
                  onClick={() => actions.updateDraft(props.draftKey, (current) => ({
                    ...current,
                    attachments: current.attachments.filter((item) => item.id !== attachment.id),
                  }))}
                  className="absolute top-1 right-1 flex size-5 cursor-pointer items-center justify-center rounded-md bg-black/65 text-white shadow-sm ring-1 ring-white/20 outline-none hover:bg-black/80 focus-visible:ring-white pointer-coarse:after:absolute pointer-coarse:after:size-full pointer-coarse:after:min-h-9 pointer-coarse:after:min-w-9"
                >
                  <XIcon className="size-3" />
                </button>
              </div>
            ))}
          </div>
        ) : null}
        <textarea
          ref={textareaRef}
          data-composer={props.draftKey}
          value={draft}
          rows={1}
          // Read-only, not disabled: a draft left in a finished conversation can still be copied out.
          readOnly={props.readOnly}
          placeholder={props.placeholder}
          onChange={(event) => {
            caretRef.current = {
              draftKey: props.draftKey,
              start: event.target.selectionStart,
              end: event.target.selectionEnd,
            };
            setDraft(event.target.value);
            updateTrigger(event.target.value, event.target.selectionStart);
          }}
          onSelect={(event) => {
            if (document.activeElement === event.currentTarget) {
              caretRef.current = {
                draftKey: props.draftKey,
                start: event.currentTarget.selectionStart,
                end: event.currentTarget.selectionEnd,
              };
            }
            updateTrigger(event.currentTarget.value, event.currentTarget.selectionStart);
          }}
          onBlur={(event) => {
            caretRef.current = {
              draftKey: props.draftKey,
              start: event.currentTarget.selectionStart,
              end: event.currentTarget.selectionEnd,
            };
            setTimeout(() => setTrigger(null), 120);
          }}
          onPaste={(event) => {
            const data = event.clipboardData;
            const fromFiles = [...data.files].filter(isImageFile);
            const images =
              fromFiles.length > 0
                ? fromFiles
                : [...data.items]
                    .map((item) => (item.kind === "file" && item.type.startsWith("image/") ? item.getAsFile() : null))
                    .filter((file): file is File => file !== null);
            if (images.length > 0) {
              event.preventDefault();
              void addFiles(images);
            } else if (!data.getData("text/plain")) {
              readClipboardImage().then(
                (image) => image && addFilesRef.current([image]),
                (failure) => toast.error(t("composer.pasteImageFailed", { error: errorMessage(failure) })),
              );
            }
          }}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing || event.keyCode === 229) return;
            if (event.key === "Enter" && window.matchMedia("(pointer: coarse)").matches) return;
            if (trigger && suggestions.length > 0) {
              if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                event.preventDefault();
                const delta = event.key === "ArrowDown" ? 1 : -1;
                setHighlightKey(suggestions[(highlight + delta + suggestions.length) % suggestions.length]!.key);
                return;
              }
              if (event.key === "Enter" || event.key === "Tab") {
                event.preventDefault();
                accept(highlight);
                return;
              }
            }
            if (event.key === "Escape" && trigger) {
              event.preventDefault();
              setTrigger(null);
              return;
            }
            if (sendsMessage(event, usePrefs.getState().sendKey, draft)) {
              event.preventDefault();
              submit();
            }
          }}
          className="block max-h-[calc(var(--verre-viewport-height,100dvh)*0.4)] min-h-[2.625rem] w-full resize-none bg-transparent px-4 pt-3 pb-1 text-base leading-relaxed text-foreground outline-none placeholder:text-placeholder read-only:cursor-default read-only:text-muted-foreground sm:text-sm"
        />
        <div className="flex items-end gap-1.5 px-2 pt-1 pb-2">
          <div className="flex min-w-0 flex-1 items-center gap-x-0.5">
            <Menu>
              <Tip label={t("composer.add")}>
                <MenuTrigger disabled={props.readOnly} className={cn(composerControlClass, "px-1.5")} aria-label={t("composer.add")}>
                  <PlusIcon />
                </MenuTrigger>
              </Tip>
              <MenuPopup side="top" align="start" className="w-56" finalFocus={textareaRef}>
                <MenuItem disabled={props.readOnly} onClick={attach}>
                  <ImagePlusIcon />
                  <span className="flex min-w-0 flex-col">
                    <span className="truncate">{t("composer.attach")}</span>
                    {!props.imageInput ? <MenuItemHint>{t("composer.noImages", { agent: props.agentName })}</MenuItemHint> : null}
                  </span>
                </MenuItem>
                {canMention ? (
                  <MenuItem onClick={startMention}>
                    <FileIcon />
                    <span className="min-w-0 flex-1 truncate">{t("composer.mentionFile")}</span>
                    <kbd className="font-mono text-xs text-muted-foreground">@</kbd>
                  </MenuItem>
                ) : null}
                {canCommand ? (
                  <MenuItem onClick={startCommand}>
                    <SlashIcon />
                    <span className="min-w-0 flex-1 truncate">{t("composer.slashCommand")}</span>
                    <kbd className="font-mono text-xs text-muted-foreground">/</kbd>
                  </MenuItem>
                ) : null}
              </MenuPopup>
            </Menu>
            {props.leading}
            <div ref={slotsRef} className={cn("flex min-w-0 flex-1 items-center gap-x-0.5", fit.wrap && "flex-wrap gap-y-1")}>
              {primary.map((option, index) =>
                fit.hidden.has(index) ? null : (
                  <OptionPicker
                    key={option.id}
                    option={option}
                    defaultValue={props.defaultOptions?.[option.id]}
                    iconOnly={fit.iconOnly.has(index)}
                    disabled={props.readOnly}
                    onChange={(value) => props.onOptionChange(option.id, value)}
                  />
                ),
              )}
              {overflow.length > 0 ? (
                <Popover open={moreOpen} onOpenChange={setMoreOpen}>
                  <Tip label={t("composer.moreOptions")}>
                    <PopoverTrigger disabled={props.readOnly} className={cn(composerControlClass, "px-1.5")} aria-label={t("composer.moreOptions")}>
                      <SlidersHorizontalIcon />
                    </PopoverTrigger>
                  </Tip>
                  <PopoverPopup side="top" align="start" className="w-80 max-w-[calc(100vw-2rem)] p-1.5">
                    {overflow.map((option) => (
                      <div key={option.id} className="flex min-w-0 flex-wrap items-center gap-x-3 rounded-md ps-2">
                        <span className="min-w-0 text-sm text-muted-foreground" title={optionText(t, option.description ?? option.name)}>
                          {optionText(t, option.name)}
                        </span>
                        <div className="ms-auto flex min-w-0 max-w-full">
                          <OptionPicker
                            option={option}
                            defaultValue={props.defaultOptions?.[option.id]}
                            disabled={props.readOnly}
                            onChange={(value) => props.onOptionChange(option.id, value)}
                            fullWidth
                          />
                        </div>
                      </div>
                    ))}
                  </PopoverPopup>
                </Popover>
              ) : null}
            </div>
            <div ref={probeRef} aria-hidden inert className="pointer-events-none invisible absolute top-0 left-0 flex w-max items-center">
              {primary.map((option) => (
                <span key={option.id} data-probe="option" className="flex">
                  <OptionPicker option={option} defaultValue={props.defaultOptions?.[option.id]} disabled onChange={() => undefined} />
                </span>
              ))}
              {iconProbe ? (
                <span data-probe="icon" className="flex">
                  <OptionPicker option={iconProbe} iconOnly disabled onChange={() => undefined} />
                </span>
              ) : null}
              <span data-probe="more" className={cn(composerControlClass, "px-1.5")}>
                <SlidersHorizontalIcon />
              </span>
            </div>
          </div>
          <input
            ref={fileInputRef}
            type="file"
            accept={IMAGE_TYPES.join(",")}
            multiple
            hidden
            onChange={(event) => {
              if (event.target.files) void addFiles(event.target.files);
              event.target.value = "";
            }}
          />
          <div className="flex shrink-0 items-center gap-1.5">
            {!props.readOnly && window.isSecureContext ? (
              <VoiceButton key={props.draftKey} ref={voiceRef} draftKey={props.draftKey} contextTerms={voiceContextTerms} onTranscript={insertTranscript} onBusy={setDictating} />
            ) : null}
            {stop ? (
              <Tip label={stop.label}>
                <button
                  type="button"
                  aria-label={stop.label}
                  disabled={props.stopping === "asked"}
                  onClick={stop.run}
                  className="relative flex size-9 shrink-0 pointer-coarse:after:absolute pointer-coarse:after:size-full pointer-coarse:after:min-h-11 cursor-pointer disabled:cursor-default disabled:opacity-64 items-center justify-center rounded-full bg-destructive/90 text-white shadow-xs shadow-destructive/24 inset-shadow-[0_1px_rgb(255_255_255/16%)] transition-colors hover:bg-destructive sm:size-8"
                >
                  {props.stopping === "asked" ? <Spinner className="size-3.5" /> : stopIcon}
                </button>
              </Tip>
            ) : null}
            {!stop || hasContent || dictating ? (
              <Tip label={props.sendBlocked ?? (sendsAfterVoice ? t("voice.sendsAfter") : props.running ? (props.midTurnInput ? t("composer.steer") : t("composer.queue")) : t("composer.send"))}>
                <button
                  type="button"
                  aria-label={t("composer.send")}
                  disabled={!canSend && !(dictating && !props.sendBlocked && !sending)}
                  onClick={() => submit()}
                  className="relative flex size-9 shrink-0 pointer-coarse:after:absolute pointer-coarse:after:size-full pointer-coarse:after:min-h-11 items-center justify-center rounded-full bg-message-action text-message-action-foreground shadow-xs shadow-message-action/24 transition-all duration-150 enabled:cursor-pointer enabled:inset-shadow-[0_1px_rgb(255_255_255/16%)] enabled:hover:scale-105 enabled:hover:bg-message-action-hover disabled:bg-foreground/12 disabled:text-muted-foreground disabled:shadow-none sm:size-8"
                >
                  {sending || sendsAfterVoice ? (
                    <Spinner className="size-3.5" />
                  ) : (
                    <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden="true">
                      <path d="M7 11.5V2.5M7 2.5L3 6.5M7 2.5L11 6.5" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
                    </svg>
                  )}
                </button>
              </Tip>
            ) : null}
          </div>
        </div>
      </div>
      {props.below || contextVisible || limitsVisible ? (
        <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 px-1 pt-1.5 text-muted-foreground">
          <div className="flex min-w-0 items-center gap-1">{props.below}</div>
          {contextVisible || limitsVisible ? (
            <div className="ms-auto flex min-w-0 items-center gap-0.5">
              {contextVisible ? <ContextMeter {...context} /> : null}
              {limitsVisible ? <RateLimitBadge source={limits} /> : null}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

const stopIcon = (
  <svg width="12" height="12" viewBox="0 0 12 12" fill="currentColor" aria-hidden="true">
    <rect x="2" y="2" width="8" height="8" rx="1.5" />
  </svg>
);

function ContextMeter({ percent, tokens }: ContextLevel) {
  const t = useT();
  const ratio = percent / 100;
  const tone: UsageTone = percent >= 90 ? "error" : percent >= 80 ? "warning" : null;
  const radius = 6;
  const circumference = 2 * Math.PI * radius;
  const summary = t("composer.contextUsed", { n: percent });
  const details = (
    <div className="flex flex-col gap-0.5">
      <span className="text-foreground">{summary}</span>
      {tokens ? (
        <span className="text-muted-foreground tabular-nums">
          {t("composer.contextTokens", { used: formatTokens(tokens.used), window: formatTokens(tokens.window) })}
        </span>
      ) : null}
    </div>
  );
  return (
    <Tip label={details}>
      <span role="img" tabIndex={0} aria-label={summary} className={usageChipClass}>
        <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden className="shrink-0 -rotate-90">
          <circle cx="8" cy="8" r={radius} fill="none" strokeWidth="2.25" className="stroke-muted-foreground/30 dark:stroke-muted-foreground/20" />
          {ratio > 0 ? (
            <circle
              cx="8"
              cy="8"
              r={radius}
              fill="none"
              strokeWidth="2.25"
              strokeLinecap="round"
              strokeDasharray={circumference}
              strokeDashoffset={circumference * (1 - ratio)}
              className={tone === "error" ? "stroke-error" : tone === "warning" ? "stroke-warning" : "stroke-muted-foreground"}
            />
          ) : null}
        </svg>
        <span className="text-muted-foreground">{t("composer.contextShort")}</span>
        <span className={usageValueClass(tone)}>{percent}%</span>
      </span>
    </Tip>
  );
}
