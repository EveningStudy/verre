import { describe, expect, it } from "vitest";
import { type ComposerSlots, fitComposerSlots } from "./composerFit";

/** Model, thinking, permission mode, approvals: the order every agent uses. */
const base: ComposerSlots = {
  widths: [140, 90, 110, 100],
  modelMinWidth: 80,
  iconWidth: 28,
  moreWidth: 28,
  gap: 4,
  available: 1000,
  isModel: [true, false, false, false],
  danger: [false, false, false, false],
  hasExtra: false,
};

const fit = (patch: Partial<ComposerSlots>) => {
  const result = fitComposerSlots({ ...base, ...patch });
  return { hidden: [...result.hidden].sort(), iconOnly: [...result.iconOnly].sort(), wrap: result.wrap };
};

describe("fitComposerSlots", () => {
  it("leaves everything alone when it fits", () => {
    expect(fit({})).toEqual({ hidden: [], iconOnly: [], wrap: false });
  });

  it("turns settings into icons from the last one backwards", () => {
    expect(fit({ available: 140 + 90 + 110 + 28 + 12 })).toEqual({ hidden: [], iconOnly: [3], wrap: false });
  });

  it("moves safe settings into the overflow menu after all are icons", () => {
    // The overflow button costs as much as the icon it replaces, so the first move frees no room.
    expect(fit({ available: 140 + 28 + 28 + 28 + 11 })).toEqual({ hidden: [2, 3], iconOnly: [1], wrap: false });
  });

  it("never hides an active danger mode", () => {
    const result = fit({ available: 140 + 28 + 4, danger: [false, false, true, false] });
    expect(result.hidden).not.toContain(2);
    expect(result.iconOnly).toContain(2);
  });

  it("truncates the model label before making it an icon, and wraps as a last resort", () => {
    expect(fit({ available: 80 + 28 + 4, widths: [140, 90], isModel: [true, false], danger: [false, false] })).toEqual({
      hidden: [1],
      iconOnly: [],
      wrap: false,
    });
    expect(fit({ available: 10 })).toEqual({ hidden: [1, 2, 3], iconOnly: [0], wrap: true });
  });

  it("keeps the overflow button when other settings live there", () => {
    expect(fit({ available: 140 + 90 + 110 + 100 + 12, hasExtra: true })).toEqual({ hidden: [], iconOnly: [3], wrap: false });
  });
});
