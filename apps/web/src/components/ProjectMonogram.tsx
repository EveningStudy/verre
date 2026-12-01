// Monogram derivation and palette adapted from T3 Code (MIT).
import { cn } from "~/lib/utils";

const SINGLE_GLYPH_SCRIPT = /^[\p{scx=Han}\p{scx=Hiragana}\p{scx=Katakana}\p{scx=Hangul}]/u;

const PROJECT_ICON_COLORS = [
  "text-red-600 dark:text-red-400",
  "text-orange-600 dark:text-orange-400",
  "text-amber-700 dark:text-amber-400",
  "text-lime-700 dark:text-lime-400",
  "text-green-700 dark:text-green-400",
  "text-emerald-700 dark:text-emerald-400",
  "text-teal-700 dark:text-teal-400",
  "text-cyan-700 dark:text-cyan-400",
  "text-sky-700 dark:text-sky-400",
  "text-blue-600 dark:text-blue-400",
  "text-indigo-600 dark:text-indigo-400",
  "text-violet-600 dark:text-violet-400",
  "text-purple-600 dark:text-purple-400",
  "text-fuchsia-600 dark:text-fuchsia-400",
  "text-pink-600 dark:text-pink-400",
  "text-rose-600 dark:text-rose-400",
] as const;

const graphemeSegmenter =
  typeof Intl !== "undefined" && "Segmenter" in Intl ? new Intl.Segmenter(undefined, { granularity: "grapheme" }) : null;

function graphemesOf(text: string): string[] {
  return graphemeSegmenter ? Array.from(graphemeSegmenter.segment(text), (part) => part.segment) : Array.from(text);
}

export function projectMonogram(name: string): string {
  const words = name.normalize("NFKC").trim().match(/[\p{L}\p{M}\p{N}]+/gu) ?? [];
  const firstWord = words[0];
  if (!firstWord) return "PR";

  const glyphs = graphemesOf(firstWord);
  const first = glyphs[0] ?? "P";
  if (SINGLE_GLYPH_SCRIPT.test(first)) return first;
  if (words.length === 1 && glyphs.length === 1) return first.toUpperCase();

  const second =
    glyphs.slice(1).find((glyph) => /\p{N}/u.test(glyph)) ??
    (words.length > 1 ? graphemesOf(words.at(-1) ?? "")[0] : glyphs.at(-1)) ??
    first;
  return graphemesOf(`${first}${second}`.toUpperCase()).slice(0, 2).join("");
}

export function projectColorClass(name: string): string {
  const seed = name.normalize("NFKC").trim().toLocaleLowerCase("en-US") || "project";
  let index = 0;
  for (const glyph of seed) {
    index = (index * 31 + (glyph.codePointAt(0) ?? 0)) % PROJECT_ICON_COLORS.length;
  }
  return PROJECT_ICON_COLORS[index] ?? PROJECT_ICON_COLORS[0];
}

export function ProjectMonogram({ name, className }: { name: string; className?: string }) {
  const text = projectMonogram(name);
  const glyphs = graphemesOf(text);
  const single = glyphs.length <= 1;
  const cjk = single && SINGLE_GLYPH_SCRIPT.test(text);
  return (
    <span aria-hidden="true" data-slot="project-monogram" className={cn("inline-flex size-4 shrink-0 items-center justify-center", className)}>
      <svg
        viewBox="0 0 16 16"
        className={cn("mx-0! size-full overflow-hidden rounded-[25%] select-none", projectColorClass(name))}
        style={{ backgroundColor: "color-mix(in srgb, currentColor 14%, transparent)" }}
      >
        <text
          x="8"
          y={cjk ? "8.35" : "8.2"}
          textAnchor="middle"
          dominantBaseline="central"
          fill="currentColor"
          className={cjk ? "font-sans" : "font-mono"}
          fontSize={cjk ? "9.5" : single ? "9" : "7.5"}
          fontWeight={cjk ? "600" : "700"}
          letterSpacing={single ? undefined : "-0.02em"}
          textRendering="geometricPrecision"
        >
          {text}
        </text>
      </svg>
    </span>
  );
}
