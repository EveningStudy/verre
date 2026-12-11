import { MessageCircleQuestionIcon, QuoteIcon } from "lucide-react";
import { type RefObject, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useT } from "~/i18n";
import { quoteMarkdown } from "~/lib/quote";
import { actions, canAskSide, useStore } from "~/state/store";
import { Button } from "../ui/button";
import { insertComposerBlock } from "./Composer";

const GAP = 6;
const EDGE = 8;
/** Touch handles and keyboard selection change the selection in small steps; wait for them to settle. */
const SETTLE_MS = 250;

type Box = { top: number; bottom: number; left: number; right: number };

interface Shown {
  first: Box;
  last: Box;
  bounds: Box;
}

function box(rect: DOMRect | Box): Box {
  return { top: rect.top, bottom: rect.bottom, left: rect.left, right: rect.right };
}

function quoteSource(node: Node): HTMLElement | null {
  return (node instanceof Element ? node : node.parentElement)?.closest<HTMLElement>("[data-quote-source]") ?? null;
}

/** The current selection when it is one range inside a single agent answer in `scroller`. */
function quotableRange(scroller: HTMLElement): { range: Range; text: string } | null {
  const selection = window.getSelection();
  if (!selection || selection.isCollapsed || selection.rangeCount !== 1) return null;
  const range = selection.getRangeAt(0);
  const source = quoteSource(range.startContainer);
  if (!source || source !== quoteSource(range.endContainer) || !scroller.contains(source)) return null;
  const text = selection.toString();
  return text.trim() ? { range, text } : null;
}

const activeQuoters = new Map<string, () => boolean>();

/** Triggered by the remappable quoteSelection shortcut. Returns true when a valid selection was quoted. */
export function quoteActiveSelection(threadId: string): boolean {
  return activeQuoters.get(threadId)?.() ?? false;
}

/** Floating actions for text selected inside one agent answer: quote it into the composer, or ask a
 * side question about it where the agent has side questions. */
export function SelectionActions({ threadId, scrollerRef }: { threadId: string; scrollerRef: RefObject<HTMLDivElement | null> }) {
  const t = useT();
  const canQuote = useStore((s) => !!(s.threads[threadId] ?? s.open[threadId]?.summary)?.resumable);
  const canAsk = useStore((s) => canAskSide(s, threadId));
  const enabled = canQuote || canAsk;
  const [shown, setShown] = useState<Shown | null>(null);
  const [spot, setSpot] = useState<{ x: number; y: number } | null>(null);
  /** The bar is on screen: shown, and with room to place it. */
  const visibleRef = useRef(false);
  const barRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!enabled || !scroller) return;
    let pointerDown = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let readFrame = 0;
    let placeFrame = 0;
    let range: Range | null = null;

    const cancel = () => {
      clearTimeout(timer);
      cancelAnimationFrame(readFrame);
      cancelAnimationFrame(placeFrame);
    };
    const hide = () => {
      range = null;
      setShown(null);
    };
    const place = () => {
      if (!range) return;
      const bounds = scroller.getBoundingClientRect();
      const lines = [...range.getClientRects()].filter(
        (rect) => (rect.width > 0 || rect.height > 0) && rect.bottom > bounds.top && rect.top < bounds.bottom,
      );
      const first = lines[0];
      const last = lines.at(-1);
      setShown(first && last ? { first: box(first), last: box(last), bounds: box(bounds) } : null);
    };
    const read = () => {
      const quotable = quotableRange(scroller);
      if (!quotable) return hide();
      range = quotable.range;
      place();
    };
    const schedule = (delay: number) => {
      cancel();
      timer = setTimeout(() => {
        readFrame = requestAnimationFrame(read);
      }, delay);
    };
    const onPointerDown = (event: PointerEvent) => {
      if (barRef.current?.contains(event.target as Node)) return;
      if (event.isPrimary && event.button === 0) pointerDown = true;
      cancel();
      hide();
    };
    const onPointerUp = (event: PointerEvent) => {
      if (!event.isPrimary || !pointerDown) return;
      pointerDown = false;
      schedule(0);
    };
    const onPointerCancel = () => {
      if (!pointerDown) return;
      pointerDown = false;
      schedule(SETTLE_MS);
    };
    const onSelectionChange = () => {
      if (barRef.current?.contains(document.activeElement)) return;
      if (pointerDown) return;
      schedule(SETTLE_MS);
    };
    const onMove = () => {
      if (!range) return;
      cancelAnimationFrame(placeFrame);
      placeFrame = requestAnimationFrame(place);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape" && visibleRef.current) {
        const active = document.activeElement;
        if (active && active !== document.body && !scroller.contains(active) && !barRef.current?.contains(active)) return;
        event.preventDefault();
        cancel();
        hide();
        return;
      }
      if (
        event.key === "Tab" &&
        !event.shiftKey &&
        !event.altKey &&
        !event.ctrlKey &&
        !event.metaKey &&
        visibleRef.current &&
        barRef.current &&
        !barRef.current.contains(event.target as Node)
      ) {
        const active = document.activeElement;
        if (active && active !== document.body && active.closest("input, textarea, select, [contenteditable='true']")) return;
        const firstButton = barRef.current.querySelector<HTMLButtonElement>("button:not(:disabled)");
        if (!firstButton) return;
        event.preventDefault();
        event.stopPropagation();
        firstButton.focus({ preventScroll: true });
      }
    };
    // The timeline also shrinks without scrolling, e.g. when an approval card opens below it.
    const resized = new ResizeObserver(onMove);
    resized.observe(scroller);
    if (scroller.firstElementChild) resized.observe(scroller.firstElementChild);

    document.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("pointerup", onPointerUp, true);
    window.addEventListener("pointercancel", onPointerCancel, true);
    document.addEventListener("selectionchange", onSelectionChange);
    scroller.addEventListener("scroll", onMove, { capture: true, passive: true });
    window.addEventListener("resize", onMove);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      cancel();
      resized.disconnect();
      document.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("pointerup", onPointerUp, true);
      window.removeEventListener("pointercancel", onPointerCancel, true);
      document.removeEventListener("selectionchange", onSelectionChange);
      scroller.removeEventListener("scroll", onMove, { capture: true });
      window.removeEventListener("resize", onMove);
      document.removeEventListener("keydown", onKeyDown, true);
      setShown(null);
    };
  }, [enabled, scrollerRef]);

  useEffect(() => {
    if (!canQuote) return;
    const run = () => {
      const scroller = scrollerRef.current;
      const quotable = scroller ? quotableRange(scroller) : null;
      if (!quotable) return false;
      window.getSelection()?.removeAllRanges();
      setShown(null);
      insertComposerBlock(threadId, quoteMarkdown(quotable.text));
      return true;
    };
    activeQuoters.set(threadId, run);
    return () => {
      if (activeQuoters.get(threadId) === run) activeQuoters.delete(threadId);
    };
  }, [canQuote, scrollerRef, threadId]);

  useLayoutEffect(() => {
    const bar = barRef.current;
    const showAt = (next: { x: number; y: number } | null) => {
      visibleRef.current = next !== null;
      setSpot(next);
    };
    if (!shown || !bar) {
      showAt(null);
      return;
    }
    const { width, height } = bar.getBoundingClientRect();
    const { first, last, bounds } = shown;
    const top = Math.max(bounds.top, 0) + EDGE;
    const floor = Math.min(bounds.bottom, window.innerHeight) - EDGE;
    if (floor - top < height) {
      showAt(null);
      return;
    }
    const below = last.bottom + GAP + height <= floor;
    const x = below ? last.right - width / 2 : first.left;
    const y = below ? last.bottom + GAP : first.top - GAP - height;
    const minX = Math.max(bounds.left, 0) + EDGE;
    const maxX = Math.min(bounds.right, window.innerWidth) - width - EDGE;
    showAt({
      x: Math.max(minX, Math.min(x, maxX)),
      y: Math.max(top, Math.min(y, floor - height)),
    });
  }, [shown]);

  if (!shown) return null;

  /** Reads the selection as it is now, since it can change after the bar appeared. A selection that
   * no longer fits is left alone for the user, and the bar just closes. */
  const take = () => {
    const scroller = scrollerRef.current;
    const quotable = scroller ? quotableRange(scroller) : null;
    if (quotable) window.getSelection()?.removeAllRanges();
    setShown(null);
    return quotable ? quoteMarkdown(quotable.text) : null;
  };
  const quote = () => {
    const block = take();
    if (block) insertComposerBlock(threadId, block);
  };
  const ask = () => {
    const block = take();
    if (!block) return;
    actions.quoteAside(threadId, block);
    requestAnimationFrame(() =>
      requestAnimationFrame(() => {
        const input = document.querySelector<HTMLTextAreaElement>(`textarea[data-side-input="${CSS.escape(threadId)}"]`);
        if (!input || input.disabled) return;
        input.focus();
        input.setSelectionRange(input.value.length, input.value.length);
      }),
    );
  };

  return createPortal(
    <div
      ref={barRef}
      data-selection-actions
      className="fixed z-40 flex items-center gap-0.5 rounded-lg border bg-popover p-0.5 text-popover-foreground shadow-md/5 not-dark:bg-clip-padding"
      style={spot ? { left: spot.x, top: spot.y } : { left: 0, top: 0, visibility: "hidden" }}
      onPointerDown={(event) => event.preventDefault()}
      onMouseDown={(event) => event.preventDefault()}
    >
      {canQuote ? (
        <Button size="xs" variant="ghost" onClick={quote}>
          <QuoteIcon />
          {t("selection.quote")}
        </Button>
      ) : null}
      {canAsk ? (
        <Button size="xs" variant="ghost" onClick={ask}>
          <MessageCircleQuestionIcon />
          {t("side.title")}
        </Button>
      ) : null}
    </div>,
    document.body,
  );
}
