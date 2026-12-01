import { Marked, type Token, type Tokens } from "marked";
import { useEffect, useState } from "react";

export type MathRenderFn = (tex: string, displayMode: boolean) => string | null;

export interface MathToken extends Tokens.Generic {
  type: "math";
  raw: string;
  text: string;
  display: boolean;
}

let loaded: MathRenderFn | null = null;
let loading: Promise<MathRenderFn | null> | null = null;

function ensureMath(): Promise<MathRenderFn | null> {
  if (loaded) return Promise.resolve(loaded);
  loading ??= import("./mathRenderer")
    .then((mod) => {
      loaded = mod.renderMath;
      return loaded;
    })
    .catch(() => {
      loading = null;
      return null;
    });
  return loading;
}

export function useMathRenderer(enabled: boolean): MathRenderFn | null {
  const [fn, setFn] = useState<MathRenderFn | null>(() => loaded);
  useEffect(() => {
    if (!enabled || fn) return;
    let active = true;
    void ensureMath().then((ready) => {
      if (active && ready) setFn(() => ready);
    });
    return () => {
      active = false;
    };
  }, [enabled, fn]);
  return fn;
}

const ASCII_WORD = /[A-Za-z0-9]/;
const MATH_SIGNAL = /[\\^_{}=+\-*/<>|]/;

function validInlineDollar(body: string, prevChar: string | undefined, nextChar: string | undefined): boolean {
  if (!body || /^\s|\s$/.test(body) || body.endsWith("\\")) return false;
  if (prevChar && (ASCII_WORD.test(prevChar) || prevChar === "$" || prevChar === "\\")) return false;
  if (nextChar && (ASCII_WORD.test(nextChar) || nextChar === "$" || nextChar === "{")) return false;
  if (/^\d[\d,.]*$/.test(body)) return false;
  if (/^\d/.test(body) && /\s/.test(body) && !MATH_SIGNAL.test(body)) return false;
  return true;
}

function scanInlineDollar(src: string): { raw: string; body: string; nextChar: string | undefined } | null {
  if (!src.startsWith("$") || src.startsWith("$$")) return null;
  for (let i = 1; i < src.length; i++) {
    const ch = src[i]!;
    if (ch === "\n") return null;
    if (ch === "\\") {
      i++;
      continue;
    }
    if (ch === "$") {
      const body = src.slice(1, i);
      const raw = src.slice(0, i + 1);
      return { raw, body, nextChar: src[i + 1] };
    }
  }
  return null;
}

function maskMathSpans(src: string): string {
  return src
    .replace(/\$\$[\s\S]+?\$\$|\\\[[\s\S]+?\\\]|\\\([^\n]+?\\\)/g, (m) => m.replace(/[^\n]/g, "a"))
    .replace(/\$[^\n$]+?\$/g, (m, offset: number, whole: string) => {
      const prev = offset > 0 ? whole[offset - 1] : undefined;
      const next = whole[offset + m.length];
      return validInlineDollar(m.slice(1, -1), prev, next) ? "a".repeat(m.length) : m;
    });
}

const BLOCK_DOLLAR = /^[ ]{0,3}\$\$(?:\r?\n([\s\S]+?)\r?\n[ ]{0,3}\$\$|([^\r\n]+?)\$\$)[ \t]*(?:\r?\n|$)/;
const BLOCK_BRACKET = /^[ ]{0,3}\\\[(?:\r?\n([\s\S]+?)\r?\n[ ]{0,3}\\\]|([^\r\n]+?)\\\])[ \t]*(?:\r?\n|$)/;
const INLINE_DOUBLE_DOLLAR = /^\$\$(?!\$)((?:(?!\n\s*\n)[\s\S])+?)\$\$(?!\$)/;
const INLINE_BRACKET = /^\\\[((?:(?!\n\s*\n)[\s\S])+?)\\\]/;
const INLINE_PAREN = /^\\\(([^\n]+?)\\\)/;

const markdownParser = new Marked({
  gfm: true,
  breaks: true,
  hooks: {
    emStrongMask: maskMathSpans,
  },
  extensions: [
    {
      name: "math",
      level: "block",
      start(src) {
        const lineRe = /(?:^|\n)([ ]{0,3}(?:\$\$|\\\[))/g;
        let match: RegExpExecArray | null;
        while ((match = lineRe.exec(src)) !== null) {
          const idx = match[0].startsWith("\n") ? match.index + 1 : match.index;
          const tail = src.slice(idx);
          if (BLOCK_DOLLAR.test(tail) || BLOCK_BRACKET.test(tail)) return idx;
        }
        return undefined;
      },
      tokenizer(src): MathToken | undefined {
        const dollar = BLOCK_DOLLAR.exec(src);
        if (dollar) {
          const text = (dollar[1] ?? dollar[2] ?? "").trim();
          if (text) return { type: "math", raw: dollar[0], text, display: true };
        }
        const bracket = BLOCK_BRACKET.exec(src);
        if (bracket) {
          const text = (bracket[1] ?? bracket[2] ?? "").trim();
          if (text) return { type: "math", raw: bracket[0], text, display: true };
        }
        return undefined;
      },
    },
    {
      name: "mathInline",
      level: "inline",
      start(src) {
        const idx = src.search(/\$|\\\(|\\\[/);
        return idx < 0 ? undefined : idx;
      },
      tokenizer(src, tokens): MathToken | undefined {
        if (src.startsWith("$$")) {
          const match = INLINE_DOUBLE_DOLLAR.exec(src);
          const text = match?.[1]?.trim();
          if (match && text) return { type: "math", raw: match[0], text, display: true };
          return undefined;
        }
        if (src.startsWith("\\[")) {
          const match = INLINE_BRACKET.exec(src);
          const text = match?.[1]?.trim();
          if (match && text) return { type: "math", raw: match[0], text, display: true };
          return undefined;
        }
        if (src.startsWith("\\(")) {
          const match = INLINE_PAREN.exec(src);
          const text = match?.[1]?.trim();
          if (match && text) return { type: "math", raw: match[0], text, display: false };
          return undefined;
        }
        if (src.startsWith("$")) {
          const scanned = scanInlineDollar(src);
          if (!scanned) return undefined;
          const prevRaw = tokens.at(-1)?.raw;
          const prevChar = prevRaw ? prevRaw[prevRaw.length - 1] : undefined;
          if (!validInlineDollar(scanned.body, prevChar, scanned.nextChar)) return undefined;
          return { type: "math", raw: scanned.raw, text: scanned.body, display: false };
        }
        return undefined;
      },
    },
  ],
});

export function isMathCodeLang(lang: string | undefined): boolean {
  return lang?.trim().split(/\s/)[0]?.toLowerCase() === "math";
}

export function isClosedFence(raw: string): boolean {
  const trimmed = raw.replace(/\r?\n$/, "");
  const open = /^[ ]{0,3}(`{3,}|~{3,})/.exec(trimmed);
  if (!open) return false;
  const marker = open[1]!;
  const lines = trimmed.split(/\r?\n/);
  if (lines.length < 2) return false;
  const last = lines.at(-1)!;
  const close = /^[ ]{0,3}(`{3,}|~{3,})[ \t]*$/.exec(last);
  return !!close && close[1]![0] === marker[0] && close[1]!.length >= marker.length;
}

export function tokensContainMath(tokens: readonly Token[]): boolean {
  for (const token of tokens) {
    if (token.type === "math") return true;
    if (token.type === "code" && isMathCodeLang(token.lang) && isClosedFence(token.raw)) return true;
    if ("tokens" in token && Array.isArray(token.tokens) && tokensContainMath(token.tokens)) return true;
    if (token.type === "list" && "items" in token && Array.isArray(token.items)) {
      for (const item of token.items) {
        if (Array.isArray(item.tokens) && tokensContainMath(item.tokens)) return true;
      }
    }
    if (token.type === "table" && "header" in token && "rows" in token) {
      const header = token.header as { tokens: Token[] }[];
      const rows = token.rows as { tokens: Token[] }[][];
      if (header.some((cell) => tokensContainMath(cell.tokens))) return true;
      if (rows.some((row) => row.some((cell) => tokensContainMath(cell.tokens)))) return true;
    }
  }
  return false;
}

export function lexMarkdown(text: string): Token[] {
  return markdownParser.lexer(text);
}
