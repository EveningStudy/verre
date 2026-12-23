// Scroll target and pane-ownership helpers for Timeline; nested-scroll and follow
// state concepts adapted from T3 Code (MIT).

export type FollowMode = "following" | "released";

/** History loads while the reader is still this many screens away: folded tool calls make a page
 * of items very short, so one screen is used up before the next page arrives. */
const LOAD_AHEAD_SCREENS = 3;
const MIN_LOAD_AHEAD_PX = 600;

export function loadAheadPx(scroller: Pick<HTMLElement, "clientHeight">): number {
  return Math.max(MIN_LOAD_AHEAD_PX, scroller.clientHeight * LOAD_AHEAD_SCREENS);
}

/** Mirrors shouldAutoLoadOlder for a reader heading down through a detached history window. A window
 * too short for the viewport, as after a jump to an old turn, fills without waiting for a scroll. */
export function shouldAutoLoadNewer(
  mode: FollowMode,
  scroller: Pick<HTMLElement, "scrollTop" | "scrollHeight" | "clientHeight">,
  upwardUntil: number,
  downwardUntil: number,
): boolean {
  if (mode === "following") return false;
  if (scroller.scrollHeight <= scroller.clientHeight + 1) return true;
  if (downwardUntil <= upwardUntil) return false;
  return scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop <= loadAheadPx(scroller);
}

export function shouldAutoLoadOlder(
  mode: FollowMode,
  scroller: Pick<HTMLElement, "scrollTop" | "scrollHeight" | "clientHeight">,
  upwardUntil: number,
  downwardUntil: number,
  now: number,
  bottomSlack: number,
): boolean {
  if (mode === "following" || downwardUntil > upwardUntil) return false;
  const distanceFromBottom = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
  if (distanceFromBottom < bottomSlack && now > upwardUntil) return false;
  return scroller.scrollTop <= loadAheadPx(scroller);
}

const LATEST_PREFILL_ITEM_LIMIT = 200;
export const MAX_LATEST_PREFILL_PAGES = 6;

/** A byte-limited first page can have very few items. Fill it and one screen above it, without
 * walking a full folded page back. */
export function shouldPrefillLatest(
  scroller: Pick<HTMLElement, "scrollHeight" | "clientHeight">,
  itemCount: number,
  pages: number,
): boolean {
  return pages < MAX_LATEST_PREFILL_PAGES &&
    itemCount < LATEST_PREFILL_ITEM_LIMIT &&
    scroller.scrollHeight < scroller.clientHeight * 2;
}

export interface VisibleAnchor {
  readonly itemId: string;
  readonly offset: number;
}

const UP_KEYS = new Set(["PageUp", "Home", "ArrowUp"]);
const DOWN_KEYS = new Set(["PageDown", "End", "ArrowDown"]);
const OVERLAY_SCROLLBAR_HIT_PX = 16;

let lastInteractedScroller: HTMLElement | null = null;

export function markInteractedScroller(scroller: HTMLElement | null): void {
  lastInteractedScroller = scroller;
}

export function clearInteractedScroller(scroller: HTMLElement): void {
  if (lastInteractedScroller === scroller) lastInteractedScroller = null;
}

export function hasScrollableHistory(scroller: HTMLElement): boolean {
  return scroller.scrollTop > 1 && scroller.scrollHeight > scroller.clientHeight + 1;
}

/** Returns true when a vertical scroll gesture at `target` scrolls `timeline` rather than a nested scrollable container. */
export function isTimelineScrollTarget(
  target: EventTarget | null,
  timeline: HTMLElement,
  deltaY: number,
  wheel?: Pick<WheelEvent, "deltaX" | "shiftKey">,
): boolean {
  if (!(target instanceof Element) || !timeline.contains(target) || deltaY === 0) return false;
  if (wheel?.shiftKey || Math.abs(wheel?.deltaX ?? 0) > Math.abs(deltaY)) return false;

  for (let el: Element | null = target; el && el !== timeline; el = el.parentElement) {
    const style = getComputedStyle(el);
    if (style.overflowY !== "auto" && style.overflowY !== "scroll") continue;
    if (el.scrollHeight <= el.clientHeight + 1) continue;
    const canScroll = deltaY < 0 ? el.scrollTop > 0 : el.scrollTop < el.scrollHeight - el.clientHeight - 1;
    if (canScroll || style.overscrollBehaviorY === "contain" || style.overscrollBehaviorY === "none") {
      return false;
    }
  }
  return true;
}

export function isScrollbarHit(scroller: HTMLElement, clientX: number, target: EventTarget | null): boolean {
  if (target !== scroller) return false;
  const rect = scroller.getBoundingClientRect();
  const nativeWidth = scroller.offsetWidth - scroller.clientWidth;
  const gutter = nativeWidth > 0 ? nativeWidth : OVERLAY_SCROLLBAR_HIT_PX;
  const rtl = getComputedStyle(scroller).direction === "rtl";
  return rtl ? clientX - rect.left <= gutter : rect.right - clientX <= gutter;
}

function isEditableOrOverlayTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement || target instanceof HTMLSelectElement) {
    return true;
  }
  return Boolean(target.closest('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]'));
}

export function timelineScrollKeyDirection(
  event: KeyboardEvent,
  scroller: HTMLElement,
  isPrimary: boolean,
): "up" | "down" | null {
  if (event.defaultPrevented || event.isComposing || event.altKey) return null;

  let direction: "up" | "down" | null = null;
  if (event.key === " ") {
    if (!event.ctrlKey && !event.metaKey) direction = event.shiftKey ? "up" : "down";
  } else if (UP_KEYS.has(event.key)) {
    const allowedModifier =
      (!event.ctrlKey && !event.metaKey && !event.shiftKey) ||
      (event.key === "ArrowUp" && event.metaKey && !event.ctrlKey && !event.shiftKey) ||
      (event.key === "Home" && event.ctrlKey && !event.metaKey && !event.shiftKey);
    if (allowedModifier) direction = "up";
  } else if (DOWN_KEYS.has(event.key)) {
    const allowedModifier =
      (!event.ctrlKey && !event.metaKey && !event.shiftKey) ||
      (event.key === "ArrowDown" && event.metaKey && !event.ctrlKey && !event.shiftKey) ||
      (event.key === "End" && event.ctrlKey && !event.metaKey && !event.shiftKey);
    if (allowedModifier) direction = "down";
  }
  if (!direction) return null;

  if (isEditableOrOverlayTarget(event.target)) return null;
  if (document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]')) return null;

  const target = event.target;
  if (!(target instanceof Node)) return null;
  const deltaY = direction === "up" ? -1 : 1;
  if (scroller.contains(target)) {
    return isTimelineScrollTarget(target, scroller, deltaY) ? direction : null;
  }
  if (target === document.body || target === document.documentElement) {
    const owner = lastInteractedScroller?.isConnected ? lastInteractedScroller : null;
    if (owner === scroller || (!owner && isPrimary)) return direction;
  }
  return null;
}

export function findRowByItemId(scroller: HTMLElement, itemId: string): HTMLElement | null {
  const escaped = CSS.escape(itemId);
  const direct = scroller.querySelector<HTMLElement>(`[data-row-id="${escaped}"], [data-row-id="group:${escaped}"]`);
  if (direct) return direct;
  for (const group of scroller.querySelectorAll<HTMLElement>("[data-group-items]")) {
    if (group.dataset.groupItems?.split("\n").includes(itemId)) return group;
  }
  return null;
}

/** The first item id of the first and last rows the scroller shows. */
export function visibleRowRange(scroller: HTMLElement): { top: string; bottom: string } | null {
  const box = scroller.getBoundingClientRect();
  let top: string | null = null;
  let bottom: string | null = null;
  for (const row of scroller.querySelectorAll<HTMLElement>("[data-row-id]")) {
    const rect = row.getBoundingClientRect();
    if (rect.bottom <= box.top + 4) continue;
    if (rect.top >= box.bottom - 4) break;
    const rawId = row.dataset.rowId;
    if (!rawId) continue;
    const itemId = rawId.startsWith("group:") ? rawId.slice(6) : rawId;
    top ??= itemId;
    bottom = itemId;
  }
  return top && bottom ? { top, bottom } : null;
}

export function captureVisibleAnchor(scroller: HTMLElement, accept?: (itemId: string) => boolean): VisibleAnchor | null {
  const rows = scroller.querySelectorAll<HTMLElement>("[data-row-id]");
  if (rows.length === 0) return null;
  const scrollerTop = scroller.getBoundingClientRect().top;
  for (const row of rows) {
    const rect = row.getBoundingClientRect();
    if (rect.bottom > scrollerTop + 4) {
      const rawId = row.dataset.rowId;
      if (!rawId) continue;
      const itemId = rawId.startsWith("group:") ? rawId.slice(6) : rawId;
      if (accept && !accept(itemId)) continue;
      return { itemId, offset: rect.top - scrollerTop };
    }
  }
  const last = rows[rows.length - 1]!;
  const rawId = last.dataset.rowId;
  if (!rawId) return null;
  const itemId = rawId.startsWith("group:") ? rawId.slice(6) : rawId;
  if (accept && !accept(itemId)) return null;
  return { itemId, offset: last.getBoundingClientRect().top - scrollerTop };
}
