import type { MessageKey } from "~/i18n/en";
import { type SendKeyPref, usePrefs } from "~/state/prefs";
import { getDesktopChrome } from "./desktopChrome";
import { isMac } from "./utils";

/** Every remappable shortcut. Handlers look commands up here instead of testing keys. */
export type CommandId =
  | "palette"
  | "newThread"
  | "sidebar"
  | "find"
  | "quoteSelection"
  | "previousTurn"
  | "nextTurn"
  | "previousThread"
  | "nextThread"
  | "navBack"
  | "navForward"
  | "changes"
  | "rawLog"
  | "focusComposer"
  | "stop"
  | "voiceHold";

export type SendKey = SendKeyPref;
export const SEND_KEYS: readonly SendKey[] = ["enter", "mod-enter-multiline", "mod-enter"];

type Command = { id: CommandId; label: MessageKey; group: "app" | "thread" | "composer" };

export const COMMANDS: readonly Command[] = [
  { id: "palette", label: "keys.palette", group: "app" },
  { id: "newThread", label: "keys.newThread", group: "app" },
  { id: "sidebar", label: "keys.sidebar", group: "app" },
  { id: "previousThread", label: "keys.previousThread", group: "app" },
  { id: "nextThread", label: "keys.nextThread", group: "app" },
  { id: "navBack", label: "keys.navBack", group: "app" },
  { id: "navForward", label: "keys.navForward", group: "app" },
  { id: "find", label: "keys.find", group: "thread" },
  { id: "quoteSelection", label: "keys.quoteSelection", group: "thread" },
  { id: "previousTurn", label: "keys.previousTurn", group: "thread" },
  { id: "nextTurn", label: "keys.nextTurn", group: "thread" },
  { id: "changes", label: "keys.changes", group: "thread" },
  { id: "rawLog", label: "keys.rawLog", group: "thread" },
  { id: "focusComposer", label: "keys.focusComposer", group: "composer" },
  { id: "stop", label: "keys.stop", group: "composer" },
  { id: "voiceHold", label: "keys.voiceHold", group: "composer" },
];

/** Browsers keep Ctrl/⌘+N for a new window, so the web client gets T3 Code's alternative. */
export function defaultBinding(id: CommandId): string {
  switch (id) {
    case "palette":
      return "mod+k";
    case "newThread":
      return getDesktopChrome().chrome === "web" ? "mod+shift+o" : "mod+n";
    case "sidebar":
      return "mod+b";
    case "find":
      return "mod+f";
    case "quoteSelection":
      return "mod+shift+q";
    case "previousTurn":
      return "alt+shift+arrowup";
    case "nextTurn":
      return "alt+shift+arrowdown";
    case "previousThread":
      return "alt+arrowup";
    case "nextThread":
      return "alt+arrowdown";
    case "navBack":
      return "alt+arrowleft";
    case "navForward":
      return "alt+arrowright";
    case "changes":
      return "mod+shift+d";
    case "rawLog":
      return "mod+shift+l";
    case "focusComposer":
      return "mod+l";
    case "stop":
      return "escape";
    case "voiceHold":
      return "mod+shift+m";
  }
}

/** The binding in effect; an empty string means the user turned the shortcut off. */
export function binding(id: CommandId, overrides = usePrefs.getState().keybindings): string {
  return overrides[id] ?? defaultBinding(id);
}

export function useBinding(id: CommandId): string {
  return usePrefs((state) => binding(id, state.keybindings));
}

type Parsed = { mod: boolean; ctrl: boolean; alt: boolean; shift: boolean; key: string };

export function parseShortcut(shortcut: string): Parsed | null {
  if (!shortcut) return null;
  const parts = shortcut.toLowerCase().split("+");
  const key = parts.pop();
  if (!key) return null;
  return { mod: parts.includes("mod"), ctrl: parts.includes("ctrl"), alt: parts.includes("alt"), shift: parts.includes("shift"), key };
}

const CODE_KEYS: Record<string, string> = {
  Equal: "=",
  Minus: "-",
  BracketLeft: "[",
  BracketRight: "]",
  Backslash: "\\",
  Semicolon: ";",
  Quote: "'",
  Comma: ",",
  Period: ".",
  Slash: "/",
  Backquote: "`",
  Space: "space",
  Enter: "enter",
  NumpadEnter: "enter",
  Escape: "escape",
  Tab: "tab",
  Backspace: "backspace",
  Delete: "delete",
  ArrowUp: "arrowup",
  ArrowDown: "arrowdown",
  ArrowLeft: "arrowleft",
  ArrowRight: "arrowright",
  Home: "home",
  End: "end",
  PageUp: "pageup",
  PageDown: "pagedown",
};

/** The physical key, so shortcuts keep working with other keyboard layouts and input methods. */
function keyToken(event: KeyboardEvent): string | null {
  const code = event.code;
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^(Digit|Numpad)[0-9]$/.test(code)) return code.slice(-1);
  if (/^F([1-9]|1[0-9])$/.test(code)) return code.toLowerCase();
  return CODE_KEYS[code] ?? null;
}

const MODIFIER_KEYS = new Set(["Shift", "Control", "Alt", "Meta", "AltGraph", "CapsLock", "Fn", "OS"]);

/** AltGr reports Ctrl+Alt on Windows layouts but types a character. */
function typesCharacter(event: KeyboardEvent): boolean {
  return event.getModifierState?.("AltGraph") ?? false;
}

/** The shortcut a key press spells, or null while only modifiers are down. */
export function shortcutFromEvent(event: KeyboardEvent): string | null {
  if (MODIFIER_KEYS.has(event.key) || typesCharacter(event)) return null;
  const key = keyToken(event);
  if (!key) return null;
  const parts = [];
  if (isMac ? event.metaKey : event.ctrlKey) parts.push("mod");
  if (isMac && event.ctrlKey) parts.push("ctrl");
  if (event.altKey) parts.push("alt");
  if (event.shiftKey) parts.push("shift");
  return [...parts, key].join("+");
}

export function matchesShortcut(event: KeyboardEvent, shortcut: string): boolean {
  const parsed = parseShortcut(shortcut);
  if (!parsed) return false;
  if ((!isMac && event.metaKey) || typesCharacter(event)) return false;
  return (
    (isMac ? event.metaKey : event.ctrlKey) === parsed.mod &&
    (isMac ? event.ctrlKey : false) === parsed.ctrl &&
    event.altKey === parsed.alt &&
    event.shiftKey === parsed.shift &&
    keyToken(event) === parsed.key
  );
}

export function matchesCommand(event: KeyboardEvent, id: CommandId): boolean {
  return matchesShortcut(event, binding(id));
}

/** A shortcut without Ctrl/⌘/Alt would type into a text field, so it applies only outside one. */
export function isBareShortcut(shortcut: string): boolean {
  const parsed = parseShortcut(shortcut);
  return !!parsed && !parsed.mod && !parsed.ctrl && !parsed.alt;
}

/** Whether releasing this key ends a held shortcut. */
export function releasesShortcut(event: KeyboardEvent, shortcut: string): boolean {
  const parsed = parseShortcut(shortcut);
  if (!parsed) return false;
  if (keyToken(event) === parsed.key) return true;
  return (
    ((parsed.mod || parsed.ctrl) && (event.key === "Control" || event.key === "Meta")) ||
    (parsed.alt && event.key === "Alt") ||
    (parsed.shift && event.key === "Shift")
  );
}

const MAC_GLYPHS: Record<string, string> = { mod: "⌘", ctrl: "⌃", alt: "⌥", shift: "⇧" };
const KEY_LABELS: Record<string, string> = {
  arrowup: "↑",
  arrowdown: "↓",
  arrowleft: "←",
  arrowright: "→",
  escape: "Esc",
  enter: isMac ? "↩" : "Enter",
  space: "Space",
  tab: "Tab",
  backspace: isMac ? "⌫" : "Backspace",
  delete: "Del",
  pageup: "PgUp",
  pagedown: "PgDn",
  home: "Home",
  end: "End",
};

export function formatShortcut(shortcut: string): string {
  const parsed = parseShortcut(shortcut);
  if (!parsed) return "";
  const key = KEY_LABELS[parsed.key] ?? parsed.key.toUpperCase();
  if (isMac) {
    return [parsed.ctrl && MAC_GLYPHS.ctrl, parsed.alt && MAC_GLYPHS.alt, parsed.shift && MAC_GLYPHS.shift, parsed.mod && MAC_GLYPHS.mod, key]
      .filter(Boolean)
      .join("");
  }
  return [parsed.mod && "Ctrl", parsed.alt && "Alt", parsed.shift && "Shift", key].filter(Boolean).join("+");
}

/** For `aria-keyshortcuts`. */
export function ariaShortcut(shortcut: string): string | undefined {
  const parsed = parseShortcut(shortcut);
  if (!parsed) return undefined;
  const key = parsed.key.length === 1 ? parsed.key.toUpperCase() : parsed.key.replace(/^arrow/, "Arrow").replace(/^./, (c) => c.toUpperCase());
  return [parsed.mod && (isMac ? "Meta" : "Control"), parsed.ctrl && "Control", parsed.alt && "Alt", parsed.shift && "Shift", key]
    .filter(Boolean)
    .join("+");
}

/** The command other than `id` that already uses `shortcut`, if any. */
export function conflictFor(id: CommandId, shortcut: string): CommandId | null {
  if (!shortcut) return null;
  return COMMANDS.find((command) => command.id !== id && binding(command.id) === shortcut)?.id ?? null;
}

/** Keys the app handles itself before any remappable command sees them. */
function reservedBy(parsed: Parsed): MessageKey | null {
  if (parsed.key === "enter") return "keys.messageBox";
  const modOnly = parsed.mod && !parsed.ctrl && !parsed.alt;
  if (modOnly && (parsed.key === "=" || parsed.key === "-" || (parsed.key === "0" && !parsed.shift))) return "keys.zoom";
  if (parsed.alt && !parsed.mod && !parsed.ctrl && !parsed.shift && /^[1-9]$/.test(parsed.key)) return "keys.jumpActive";
  return null;
}

export type BindingProblem = { kind: "modifier" } | { kind: "taken"; by: MessageKey };

/** Why `id` cannot use `shortcut`; recording and resetting both go through this. */
export function bindingProblem(id: CommandId, shortcut: string): BindingProblem | null {
  if (!shortcut) return null;
  const parsed = parseShortcut(shortcut);
  if (!parsed) return { kind: "modifier" };
  const standsAlone = /^fd+$/.test(parsed.key) || (id === "stop" && parsed.key === "escape");
  if (!parsed.mod && !parsed.ctrl && !parsed.alt && !standsAlone) return { kind: "modifier" };
  const reserved = reservedBy(parsed);
  if (reserved) return { kind: "taken", by: reserved };
  const conflict = conflictFor(id, shortcut);
  return conflict ? { kind: "taken", by: COMMANDS.find((command) => command.id === conflict)!.label } : null;
}

/** Whether this key press in the composer sends the message; otherwise Enter adds a line. */
export function sendsMessage(event: Pick<KeyboardEvent, "key" | "shiftKey" | "ctrlKey" | "metaKey" | "altKey">, mode: SendKey, text: string): boolean {
  if (event.key !== "Enter" || event.shiftKey || event.altKey) return false;
  const mod = isMac ? event.metaKey : event.ctrlKey;
  if (mod) return true;
  if (event.ctrlKey || event.metaKey) return false;
  return mode === "enter" || (mode === "mod-enter-multiline" && !/[\r\n]/.test(text));
}
