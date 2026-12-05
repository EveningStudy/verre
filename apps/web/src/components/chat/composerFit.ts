import { type RefObject, useLayoutEffect, useState } from "react";

export interface ComposerFit {
  /** Primary settings, by index, that moved into the overflow menu. */
  hidden: ReadonlySet<number>;
  /** Primary settings, by index, shown by their icon only. */
  iconOnly: ReadonlySet<number>;
  /** Even the narrowest layout overflows, so the settings wrap onto a second line. */
  wrap: boolean;
}

export interface ComposerSlots {
  /** Natural width of each primary setting, in slot order. */
  widths: number[];
  /** Narrowest width a labelled model picker reaches by truncating its label. */
  modelMinWidth: number;
  iconWidth: number;
  moreWidth: number;
  gap: number;
  available: number;
  isModel: boolean[];
  /** An active danger mode never moves into the overflow menu. */
  danger: boolean[];
  /** The overflow menu holds other settings, so its button shows anyway. */
  hasExtra: boolean;
}

/** A primary setting as the fit sees it; `id` keeps the measurement in step with the options. */
export interface ComposerSlot {
  id: string;
  model: boolean;
  danger: boolean;
}

const NONE: ComposerFit = { hidden: new Set(), iconOnly: new Set(), wrap: false };

/** Keeps the composer controls on one line the way T3 Code does. Settings other than the model turn
 * into icons from the last slot backwards, then the safe ones move into the overflow menu from the
 * last slot backwards. The model label truncates after that, and turns into an icon only when even
 * a truncated label does not fit. If that still overflows, the settings wrap rather than run into
 * the send button. */
export function fitComposerSlots(slots: ComposerSlots): ComposerFit {
  const count = slots.widths.length;
  const hidden = new Set<number>();
  const iconOnly = new Set<number>();
  const width = (truncated: boolean) => {
    let total = 0;
    let shown = 0;
    slots.widths.forEach((natural, index) => {
      if (hidden.has(index)) return;
      shown += 1;
      if (iconOnly.has(index)) total += slots.iconWidth;
      else total += truncated && slots.isModel[index] ? Math.min(natural, slots.modelMinWidth) : natural;
    });
    if (slots.hasExtra || hidden.size > 0) {
      total += slots.moreWidth;
      shown += 1;
    }
    return total + slots.gap * Math.max(0, shown - 1);
  };
  const fits = (truncated: boolean) => width(truncated) <= slots.available + 0.5;
  const steps: (() => void)[] = [];
  for (let index = count - 1; index >= 0; index--) if (!slots.isModel[index]) steps.push(() => iconOnly.add(index));
  for (let index = count - 1; index >= 0; index--)
    if (!slots.isModel[index] && !slots.danger[index])
      steps.push(() => {
        hidden.add(index);
        iconOnly.delete(index);
      });
  for (const step of steps) {
    if (fits(false)) break;
    step();
  }
  for (let index = count - 1; index >= 0 && !fits(true); index--) if (slots.isModel[index]) iconOnly.add(index);
  const wrap = !fits(true);
  return hidden.size === 0 && iconOnly.size === 0 && !wrap ? NONE : { hidden, iconOnly, wrap };
}

function sameFit(a: ComposerFit, b: ComposerFit) {
  const same = (x: ReadonlySet<number>, y: ReadonlySet<number>) => x.size === y.size && [...x].every((value) => y.has(value));
  return a.wrap === b.wrap && same(a.hidden, b.hidden) && same(a.iconOnly, b.iconOnly);
}

/** Measures the settings row against an invisible copy at natural width (`data-probe` = `option`,
 * `icon` and `more`) and decides which settings shrink. */
export function useComposerFit(
  rowRef: RefObject<HTMLElement | null>,
  probeRef: RefObject<HTMLElement | null>,
  slots: ComposerSlot[],
  hasExtra: boolean,
): ComposerFit {
  const [fit, setFit] = useState<ComposerFit>(NONE);
  const signature = `${slots.map((slot) => `${slot.id}:${slot.model}:${slot.danger}`).join("|")}|${hasExtra}`;
  useLayoutEffect(() => {
    const row = rowRef.current;
    const probe = probeRef.current;
    if (!row || !probe) return;
    const isModel = slots.map((slot) => slot.model);
    const width = (element: Element | null) => element?.getBoundingClientRect().width ?? 0;
    const measure = () => {
      const options = [...probe.querySelectorAll('[data-probe="option"]')];
      const model = options.find((_, index) => isModel[index])?.firstElementChild;
      const next = fitComposerSlots({
        widths: options.map(width),
        modelMinWidth: model ? Number.parseFloat(getComputedStyle(model).minWidth) || 0 : 0,
        iconWidth: width(probe.querySelector('[data-probe="icon"]')),
        moreWidth: width(probe.querySelector('[data-probe="more"]')),
        gap: Number.parseFloat(getComputedStyle(row).columnGap) || 0,
        available: row.clientWidth,
        isModel,
        danger: slots.map((slot) => slot.danger),
        hasExtra,
      });
      setFit((current) => (sameFit(current, next) ? current : next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(row);
    // Each setting on its own: one label growing while another shrinks leaves the total unchanged.
    for (const element of probe.querySelectorAll("[data-probe]")) observer.observe(element);
    return () => observer.disconnect();
    // The signature covers the slots, which are rebuilt on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rowRef, probeRef, signature]);
  return fit;
}
