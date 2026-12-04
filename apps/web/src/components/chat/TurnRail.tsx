import { ChevronDownIcon, ChevronUpIcon } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { client } from "~/api/client";
import type { ThreadTurn } from "~/api/bindings/ThreadTurn";
import type { Item } from "~/api/types";
import { useT } from "~/i18n";
import { formatShortcut, useBinding } from "~/lib/keyboard";
import { cn } from "~/lib/utils";
import { useStore } from "~/state/store";
import { Button } from "../ui/button";
import { Tip } from "../ui/overlay";

const PREVIEW = 160;
const SPACING = 8;
const STRIP_LEFT = 16;
const STRIP_WIDTH = 24;
/** Free space the rail needs left of the conversation text. */
export const TURN_RAIL_GUTTER = STRIP_LEFT + STRIP_WIDTH + 8;
/** How far below the top edge a jumped-to prompt lands. */
export const TURN_TARGET_OFFSET = 24;

function preview(text: string) {
  const flat = text.split(/\s+/).filter(Boolean).join(" ");
  return [...flat].length > PREVIEW ? `${[...flat].slice(0, PREVIEW).join("")}…` : flat;
}

function turnsFromItems(items: Item[]): ThreadTurn[] {
  const turns: ThreadTurn[] = [];
  for (const item of items) {
    if (item.type === "user_message") {
      const text = item.content.flatMap((block) => (block.type === "text" ? [block.text] : [])).join(" ");
      turns.push({ itemId: item.id, ordinal: item.ordinal, prompt: preview(text), reply: null });
    } else if (item.type === "agent_message" && item.text.trim()) {
      const turn = turns.at(-1);
      if (turn) turn.reply = preview(item.text);
    }
  }
  return turns;
}

/** Every user turn of the thread: the loaded items, plus the core's directory for older history. */
export function useThreadTurns(threadId: string, items: Item[], enabled: boolean): ThreadTurn[] {
  const hasMore = useStore((s) => !!s.open[threadId]?.hasMore);
  const firstId = items[0]?.id;
  const [older, setOlder] = useState<ThreadTurn[]>([]);
  useEffect(() => {
    if (!enabled || !hasMore) {
      setOlder([]);
      return;
    }
    let cancelled = false;
    void client()
      .request("threads.turns", { threadId })
      .then((result) => {
        if (!cancelled) setOlder(result.turns);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, [threadId, enabled, hasMore, firstId]);
  return useMemo(() => {
    if (!enabled) return [];
    const loaded = turnsFromItems(items);
    const start = items[0]?.ordinal ?? Number.POSITIVE_INFINITY;
    return [...older.filter((turn) => turn.ordinal < start), ...loaded];
  }, [enabled, older, items]);
}

/** Which turns the viewport shows. `current` prefers the first prompt in view, otherwise the turn
 * being read; it is what previous and next step from. */
export type TurnView = { current: number; first: number; last: number };

export function turnView(turns: ThreadTurn[], top: number, bottom: number): TurnView | null {
  if (turns.length === 0) return null;
  let first = -1;
  let last = -1;
  for (let index = 0; index < turns.length; index++) {
    const nextStart = turns[index + 1]?.ordinal ?? Number.POSITIVE_INFINITY;
    if (turns[index]!.ordinal <= bottom && nextStart > top) {
      if (first < 0) first = index;
      last = index;
    }
  }
  const firstBelowTop = turns.findIndex((turn) => turn.ordinal >= top);
  const current =
    firstBelowTop < 0 ? turns.length - 1 : turns[firstBelowTop]!.ordinal <= bottom ? firstBelowTop : firstBelowTop - 1;
  return { current, first, last };
}

/** The turn previous or next leads to; `current` is -1 while the reader is above the first prompt. */
export function stepTarget(turns: ThreadTurn[], view: TurnView | null, delta: -1 | 1, atEnd: boolean): ThreadTurn | undefined {
  if (!view || (delta > 0 && atEnd)) return undefined;
  return turns[view.current + delta];
}

const steppers = new Set<(delta: -1 | 1) => void>();

/** Moves the primary timeline to the previous or next turn. */
export function stepTurn(delta: -1 | 1) {
  for (const step of steppers) step(delta);
}

export function useTurnStepper(enabled: boolean, step: (delta: -1 | 1) => void) {
  const stepRef = useRef(step);
  stepRef.current = step;
  useEffect(() => {
    if (!enabled) return;
    const handler = (delta: -1 | 1) => stepRef.current(delta);
    steppers.add(handler);
    return () => {
      steppers.delete(handler);
    };
  }, [enabled]);
}

function fisheye(distance: number | null) {
  if (distance === 0) return "scale-x-100";
  if (distance === 1) return "scale-x-[0.667]";
  if (distance === 2) return "scale-x-[0.417]";
  return "scale-x-[0.333]";
}

/** A short rail in the left gutter with one strip per user turn, modelled on T3 Code's timeline
 * minimap. Strips in view are darker; hovering magnifies nearby strips and previews the turn;
 * clicking jumps to it. Rendered only when the gutter has room. */
export function TurnRail({
  turns,
  view,
  atEnd,
  onSelect,
  onWheel,
}: {
  turns: ThreadTurn[];
  view: TurnView | null;
  atEnd: boolean;
  onSelect: (turn: ThreadTurn) => void;
  onWheel: (event: WheelEvent) => void;
}) {
  const t = useT();
  const previousKey = useBinding("previousTurn");
  const nextKey = useBinding("nextTurn");
  const [active, setActive] = useState<number | null>(null);
  const [wheelTarget, setWheelTarget] = useState<HTMLDivElement | null>(null);
  const onWheelRef = useRef(onWheel);
  onWheelRef.current = onWheel;
  useEffect(() => {
    if (!wheelTarget) return;
    const forward = (event: WheelEvent) => onWheelRef.current(event);
    wheelTarget.addEventListener("wheel", forward, { passive: false });
    return () => wheelTarget.removeEventListener("wheel", forward);
  }, [wheelTarget]);
  if (turns.length < 2) return null;

  const activeIndex = active !== null && active < turns.length ? active : null;
  const activeTurn = activeIndex === null ? undefined : turns[activeIndex];
  const current = view && view.current >= 0 && view.current < turns.length ? view.current : null;
  const previous = stepTarget(turns, view, -1, atEnd);
  const next = stepTarget(turns, view, 1, atEnd);
  const top = (index: number) => `${(index / (turns.length - 1)) * 100}%`;
  const indexAt = (element: HTMLElement, clientY: number) => {
    const rect = element.getBoundingClientRect();
    if (rect.height <= 0) return 0;
    const ratio = Math.min(1, Math.max(0, (clientY - rect.top) / rect.height));
    return Math.round(ratio * (turns.length - 1));
  };
  const label = (key: string, shortcut: string) => (shortcut ? `${key} · ${formatShortcut(shortcut)}` : key);

  return (
    <div ref={setWheelTarget} className="pointer-events-none absolute inset-y-0 left-0 z-10 select-none" style={{ width: TURN_RAIL_GUTTER }}>
      <div
        className="pointer-events-auto absolute top-1/2 -translate-y-1/2"
        style={{
          left: STRIP_LEFT,
          width: STRIP_WIDTH,
          height: `min(${(turns.length - 1) * SPACING}px, max(4rem, calc(100% - 14.75rem)))`,
        }}
      >
        <StepButton
          direction="previous"
          label={label(t("keys.previousTurn"), previousKey)}
          disabled={!previous}
          onClick={() => previous && onSelect(previous)}
        />
        <button
          type="button"
          aria-label={t("thread.turns")}
          className="absolute inset-0 cursor-pointer bg-transparent outline-none before:absolute before:inset-x-0 before:-inset-y-1 focus-visible:ring-2 focus-visible:ring-ring/70"
          onMouseDown={(event) => event.preventDefault()}
          onPointerMove={(event) => {
            if (event.buttons !== 0) return;
            setActive(indexAt(event.currentTarget, event.clientY));
          }}
          onPointerLeave={() => setActive(null)}
          onBlur={() => setActive(null)}
          onFocus={() => setActive((value) => value ?? current ?? 0)}
          onClick={(event) => {
            const turn = turns[indexAt(event.currentTarget, event.clientY)];
            if (turn) onSelect(turn);
            event.currentTarget.blur();
          }}
          onKeyDown={(event) => {
            const move = (index: number) => {
              event.preventDefault();
              setActive(Math.max(0, Math.min(turns.length - 1, index)));
            };
            if (event.key === "ArrowUp") move((activeIndex ?? 0) - 1);
            else if (event.key === "ArrowDown") move((activeIndex ?? 0) + 1);
            else if (event.key === "Home") move(0);
            else if (event.key === "End") move(turns.length - 1);
            else if ((event.key === "Enter" || event.key === " ") && activeTurn) {
              event.preventDefault();
              onSelect(activeTurn);
            }
          }}
        >
          {turns.map((turn, index) => {
            const inView = !!view && index >= view.first && index <= view.last;
            const distance = activeIndex === null ? null : Math.abs(index - activeIndex);
            return (
              <span
                key={turn.itemId}
                aria-hidden
                className={cn(
                  "pointer-events-none absolute left-0 h-0.5 w-full origin-left -translate-y-1/2 rounded-full transition-[scale,background-color] duration-150",
                  fisheye(distance),
                  distance === 0 ? "bg-foreground/70" : inView ? "bg-foreground/50" : "bg-muted-foreground/25",
                )}
                style={{ top: top(index) }}
              />
            );
          })}
        </button>
        <StepButton
          direction="next"
          label={label(t("keys.nextTurn"), nextKey)}
          disabled={!next}
          onClick={() => next && onSelect(next)}
        />
        {activeTurn && activeIndex !== null ? (
          <div
            role="tooltip"
            className="pointer-events-none absolute left-8 z-20 w-80 -translate-y-1/2 rounded-xl border bg-popover p-3 text-popover-foreground shadow-lg"
            style={{ top: top(activeIndex) }}
          >
            <p className="truncate text-sm font-medium">{activeTurn.prompt || t("thread.turnNoText")}</p>
            {activeTurn.reply ? <p className="mt-1 line-clamp-3 text-sm text-muted-foreground">{activeTurn.reply}</p> : null}
            <p className="mt-1.5 text-xs text-muted-foreground/70 tabular-nums">
              {activeIndex + 1} / {turns.length}
            </p>
          </div>
        ) : null}
      </div>
    </div>
  );
}

function StepButton({
  direction,
  label,
  disabled,
  onClick,
}: {
  direction: "previous" | "next";
  label: string;
  disabled: boolean;
  onClick: () => void;
}) {
  const Icon = direction === "previous" ? ChevronUpIcon : ChevronDownIcon;
  return (
    <Tip label={label} side={direction === "previous" ? "top" : "bottom"}>
      <span
        className={cn(
          "absolute left-1/2 inline-flex -translate-x-1/2 opacity-0 transition-opacity duration-150 hover:opacity-100 focus-within:opacity-100",
          direction === "previous" ? "bottom-[calc(100%+6px)]" : "top-[calc(100%+6px)]",
        )}
      >
        <Button
          type="button"
          size="icon-xs"
          variant="ghost-muted"
          aria-label={label}
          disabled={disabled}
          onMouseDown={(event) => event.preventDefault()}
          onClick={onClick}
        >
          <Icon />
        </Button>
      </span>
    </Tip>
  );
}
