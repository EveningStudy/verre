export const DEFAULT_SANS_FONT_STACK =
  '"Inter Variable", -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, "Microsoft YaHei UI", "PingFang SC", sans-serif';

export const DEFAULT_MONO_FONT_STACK =
  '"SF Mono", "SFMono-Regular", Menlo, Consolas, "Cascadia Mono", "Liberation Mono", "Microsoft YaHei UI", "PingFang SC", monospace';

export const DEFAULT_SERIF_FONT_STACK =
  '"Iowan Old Style", "Georgia", "Noto Serif SC", "Songti SC", "STSong", serif';

function quoteFontFamilyName(name: string): string {
  const bare = name.trim();
  if (bare.length === 0 || /[\u0000-\u001f\u007f;{}]/.test(bare)) return "";
  if (/^(['"]).*\1$/.test(bare)) return bare;
  if (/^[a-zA-Z][a-zA-Z0-9-]*$/.test(bare)) return bare;
  return `"${bare.replaceAll('"', "")}"`;
}

export function cssFontFamilies(input: string | null | undefined): string | null {
  if (!input) return null;
  const families = input
    .split(",")
    .map(quoteFontFamilyName)
    .filter((name) => name.length > 0);
  return families.length > 0 ? families.join(", ") : null;
}

const FONT_PROBE_TEXT = "mmmmmmmmMMWli1O0@# fjord";
const PROBE_FONT_SIZE = 16;
let probeCtx: CanvasRenderingContext2D | null | undefined;

function probeWidth(fontList: string, text = FONT_PROBE_TEXT): number | null {
  if (typeof document === "undefined") return null;
  if (probeCtx === undefined) {
    probeCtx = document.createElement("canvas").getContext("2d");
  }
  if (!probeCtx) return null;
  probeCtx.font = `${PROBE_FONT_SIZE}px ${fontList}`;
  return probeCtx.measureText(text).width;
}

export function isFontFamilyAvailable(family: string): boolean {
  const families = cssFontFamilies(family);
  if (families === null) return false;
  if (/^(system-ui|sans-serif|serif|monospace|ui-monospace|-apple-system)$/i.test(families)) return true;
  try {
    for (const generic of ["monospace", "serif", "sans-serif"]) {
      const baseline = probeWidth(generic);
      const candidate = probeWidth(`${families}, ${generic}`);
      if (baseline === null || candidate === null) return true;
      if (candidate !== baseline) return true;
    }
    return false;
  } catch {
    return true;
  }
}

const MONO_VARIANTS = ["normal 400", "normal 700"] as const;
const MONO_GLYPHS = ["i", "M", "W", "0", "@", "."] as const;

export function isMonospaceFamily(family: string): boolean {
  const families = cssFontFamilies(family);
  if (families === null) return true;
  if (typeof document === "undefined") return true;
  try {
    if (probeCtx === undefined) {
      probeCtx = document.createElement("canvas").getContext("2d");
    }
    if (!probeCtx) return true;
    for (const variant of MONO_VARIANTS) {
      probeCtx.font = `${variant} 32px ${families}, monospace`;
      const widths = MONO_GLYPHS.map((glyph) => probeCtx!.measureText(glyph).width);
      const ref = widths[0];
      if (!ref || ref <= 0 || widths.some((w) => !Number.isFinite(w) || w <= 0)) return true;
      if (widths.some((w) => Math.abs(w - ref) >= 0.05)) return false;
    }
    return true;
  } catch {
    return true;
  }
}
