import katex from "katex";
import "katex/dist/katex.min.css";

const MAX_TEX_LENGTH = 8_192;
const MAX_CACHE_ENTRIES = 512;
const cache = new Map<string, string | null>();

export function renderMath(tex: string, displayMode: boolean): string | null {
  if (!tex || tex.length > MAX_TEX_LENGTH) return null;
  const key = `${displayMode ? "1" : "0"}\u0000${tex}`;
  if (cache.has(key)) {
    const hit = cache.get(key) ?? null;
    cache.delete(key);
    cache.set(key, hit);
    return hit;
  }
  let html: string | null = null;
  try {
    html = katex.renderToString(tex, {
      displayMode,
      output: "html",
      throwOnError: true,
      trust: false,
      strict: "ignore",
      macros: {},
    });
  } catch {
    html = null;
  }
  if (cache.size >= MAX_CACHE_ENTRIES) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(key, html);
  return html;
}
