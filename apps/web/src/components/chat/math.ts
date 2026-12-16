import { Marked, type MarkedExtension, type Token, type Tokens } from "marked";
import { useEffect, useState } from "react";

export type MathRenderFn = (tex: string, displayMode: boolean) => string | null;

export interface MathToken extends Tokens.Generic {
  type: "math";
  raw: string;
  text: string;
  display: boolean;
}

export interface FileRefToken extends Tokens.Generic {
  type: "fileRef";
  raw: string;
  path: string;
  line?: number;
  endLine?: number;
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

const XML_ENTITIES: Record<string, string> = {
  "&amp;": "&",
  "&lt;": "<",
  "&gt;": ">",
  "&quot;": '"',
  "&#39;": "'",
  "&apos;": "'",
};

function decodeXmlAttr(value: string): string {
  return value.replace(/&(amp|lt|gt|quot|#39|apos);/g, (m) => XML_ENTITIES[m] ?? m);
}

const REF_TAG_HEAD = /^<ref_(file|snippet)\b([^<>]*?)\/?>(?:<\/ref_\1>)?/i;
const FILE_ATTR = /(?:^|\s)file\s*=\s*(?:"([^"]*)"|'([^']*)')/i;
const LINES_ATTR = /(?:^|\s)lines?\s*=\s*(?:"([^"]*)"|'([^']*)')/i;
const MAX_LINE_NUMBER = 1_000_000;

export function parseRefTag(src: string): FileRefToken | undefined {
  const match = REF_TAG_HEAD.exec(src);
  if (!match) return undefined;
  const attrs = match[2] ?? "";
  const fileMatch = FILE_ATTR.exec(attrs);
  const rawFile = fileMatch ? (fileMatch[1] ?? fileMatch[2] ?? "") : "";
  const path = decodeXmlAttr(rawFile).trim();
  if (!path || /[\r\n\u0000]/.test(path)) return undefined;

  let line: number | undefined;
  let endLine: number | undefined;
  const linesMatch = LINES_ATTR.exec(attrs);
  if (linesMatch) {
    const rawLines = (linesMatch[1] ?? linesMatch[2] ?? "").trim();
    const range = /^(\d+)(?:\s*[-–]\s*(\d+))?$/.exec(rawLines);
    if (range) {
      const start = Number(range[1]);
      const end = range[2] ? Number(range[2]) : undefined;
      if (Number.isSafeInteger(start) && start > 0 && start <= MAX_LINE_NUMBER) line = start;
      if (end !== undefined && line !== undefined && Number.isSafeInteger(end) && end >= line && end <= MAX_LINE_NUMBER) {
        endLine = end;
      }
    }
  }
  return {
    type: "fileRef",
    raw: match[0],
    path,
    ...(line ? { line } : {}),
    ...(endLine && endLine !== line ? { endLine } : {}),
  };
}

function formatCodeSpan(content: string): string {
  const longestBackticks = Math.max(0, ...[...content.matchAll(/`+/g)].map((m) => m[0].length));
  const fence = "`".repeat(longestBackticks + 1);
  const pad = content.startsWith("`") || content.endsWith("`") || content.startsWith(" ") || content.endsWith(" ") ? " " : "";
  return `${fence}${pad}${content}${pad}${fence}`;
}

export function answerMarkdown(text: string): string {
  if (!/<ref_(?:file|snippet)\b|\uE200/i.test(text)) return text;
  const protectedAndRefs =
    /(^[ ]{0,3}(`{3,}|~{3,})[^\n]*\n[\s\S]*?(?:\n[ ]{0,3}\2[ \t]*(?=\r?\n|$)|$))|(`+)([\s\S]*?)\3|\\<|(<ref_(?:file|snippet)\b[^<>]*?\/?>(?:<\/ref_(?:file|snippet)>)?)|\uE200(?:cite|visualize)\uE202[^\r\n\uE201]{1,8192}\uE201/gim;
  return text.replace(protectedAndRefs, (whole, fence, _fenceMarker, inlineTicks, _inlineBody, refTag) => {
    if (fence || inlineTicks || whole === "\\<") return whole;
    if (!refTag) {
      const visual = parseVisualization(whole);
      if (visual) return formatCodeSpan(visual.path);
      const citation = parseCitation(whole);
      return citation ? `[${citation.sources.join(", ")}]` : whole;
    }
    const parsed = parseRefTag(refTag);
    if (!parsed) return whole;
    const suffix = parsed.line ? (parsed.endLine ? `:${parsed.line}-${parsed.endLine}` : `:${parsed.line}`) : "";
    return formatCodeSpan(`${parsed.path}${suffix}`);
  });
}

function maskMathSpans(src: string): string {
  return src
    .replace(/<ref_(?:file|snippet)\b[^<>]*>/gi, (m) => `<${m.slice(1, -1).replace(/[^\n]/g, "a")}>`)
    .replace(/\$\$[\s\S]+?\$\$|\\\[[\s\S]+?\\\]|\\\([^\n]+?\\\)/g, (m) => m.replace(/[^\n]/g, "a"))
    .replace(/\$[^\n$]+?\$/g, (m, offset: number, whole: string) => {
      const prev = offset > 0 ? whole[offset - 1] : undefined;
      const next = whole[offset + m.length];
      return validInlineDollar(m.slice(1, -1), prev, next) ? "a".repeat(m.length) : m;
    });
}

const AUTOLINK_STOP =
  /[\s\x00-\x1f\x7f<>"`\\{}|\u2000-\u206f\u3000-\u303f\ufe10-\ufe6f\uff00-\uffef\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]/u;

function countChar(text: string, ch: string): number {
  let count = 0;
  for (let i = 0; i < text.length; i++) {
    if (text[i] === ch) count++;
  }
  return count;
}

/** Trims bare GFM URLs before CJK prose/punctuation and unmatched delimiters so links never swallow the rest of a sentence. */
export function trimAutolinkUrl(raw: string): string {
  const stop = raw.search(AUTOLINK_STOP);
  let url = stop >= 0 ? raw.slice(0, stop) : raw;
  let prev: string;
  do {
    prev = url;
    url = url.replace(/&[a-zA-Z0-9]+;$/, "");
    url = url.replace(/[?!.,:;*_'"~]+$/, "");
    if (url.endsWith(")") && countChar(url, ")") > countChar(url, "(")) url = url.slice(0, -1);
    else if (url.endsWith("(") && countChar(url, "(") > countChar(url, ")")) url = url.slice(0, -1);
    else if (url.endsWith("]") && countChar(url, "]") > countChar(url, "[")) url = url.slice(0, -1);
    else if (url.endsWith("[") && countChar(url, "[") > countChar(url, "]")) url = url.slice(0, -1);
  } while (url !== prev);
  return url;
}

function hasAutolinkHost(prefix: string, url: string): boolean {
  const rest = url.slice(prefix.length);
  if (!rest) return false;
  const authority = rest.split(/[/?#]/, 1)[0] ?? "";
  const host = authority.slice(authority.lastIndexOf("@") + 1);
  if (prefix.toLowerCase() === "www.") {
    return /^[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+(?::\d+)?$/.test(host);
  }
  return /^[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)*(?::\d+)?$/.test(host);
}

const BLOCK_DOLLAR = /^[ ]{0,3}\$\$(?:\r?\n([\s\S]+?)\r?\n[ ]{0,3}\$\$|([^\r\n]+?)\$\$)[ \t]*(?:\r?\n|$)/;
const BLOCK_BRACKET = /^[ ]{0,3}\\\[(?:\r?\n([\s\S]+?)\r?\n[ ]{0,3}\\\]|([^\r\n]+?)\\\])[ \t]*(?:\r?\n|$)/;
const INLINE_DOUBLE_DOLLAR = /^\$\$(?!\$)((?:(?!\n\s*\n)[\s\S])+?)\$\$(?!\$)/;
const INLINE_BRACKET = /^\\\[((?:(?!\n\s*\n)[\s\S])+?)\\\]/;
const INLINE_PAREN = /^\\\(([^\n]+?)\\\)/;

const markdownOptions: MarkedExtension = {
  gfm: true,
  breaks: true,
  hooks: {
    emStrongMask: maskMathSpans,
  },
  tokenizer: {
    url(src) {
      if (!this.options.gfm) return false;
      const cap = this.rules.inline.url.exec(src);
      if (!cap) return undefined;
      const prefix = cap[1];
      if (!prefix) return false;
      const text = trimAutolinkUrl(cap[0]);
      if (!hasAutolinkHost(prefix, text)) return undefined;
      const href = prefix.toLowerCase() === "www." ? `http://${text}` : text;
      return {
        type: "link",
        raw: text,
        text,
        href,
        autolink: true,
        tokens: [{ type: "text", raw: text, text }],
      };
    },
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
    {
      name: "fileRef",
      level: "inline",
      start(src) {
        const idx = src.search(/<ref_(?:file|snippet)\b/i);
        return idx < 0 ? undefined : idx;
      },
      tokenizer(src): FileRefToken | undefined {
        if (!/^<ref_(?:file|snippet)\b/i.test(src)) return undefined;
        return parseRefTag(src);
      },
    },
  ],
};

export interface VisualizationToken extends Tokens.Generic {
  type: "visualization";
  path: string;
  title?: string;
  wide: boolean;
}

export interface CitationToken extends Tokens.Generic {
  type: "citation";
  sources: string[];
  numbers: number[];
}

function parseVisualization(src: string): VisualizationToken | undefined {
  const match = /^ {0,3}\uE200visualize\uE202([^\r\n\uE201]{1,8192})\uE201[ \t]*(?:\r?\n|$)/.exec(src);
  if (!match) return undefined;
  try {
    const data = JSON.parse(match[1]!);
    if (typeof data?.path !== "string" || /[\0-\x1f]/.test(data.path) || !/\.html?$/i.test(data.path)) return undefined;
    return {
      type: "visualization", raw: match[0], path: data.path,
      title: typeof data.title === "string" ? data.title.trim().slice(0, 200) : undefined,
      wide: data.mode === "wide",
    };
  } catch {
    return undefined;
  }
}

function parseCitation(src: string): CitationToken | undefined {
  const match = /^\uE200cite((?:\uE202turn[\w-]{1,80}){1,32})\uE201/.exec(src);
  if (!match) return undefined;
  return { type: "citation", raw: match[0], sources: match[1]!.split("\uE202").slice(1), numbers: [] };
}

const markdownParser = new Marked(markdownOptions);
const agentParser = new Marked(markdownOptions, {
  extensions: [
    {
      name: "visualization",
      level: "block",
      start(src) {
        const index = src.search(/^ {0,3}\uE200visualize\uE202/m);
        return index < 0 ? undefined : index;
      },
      tokenizer: parseVisualization,
    },
    {
      name: "citation",
      level: "inline",
      start(src) {
        const index = src.indexOf("\uE200cite\uE202");
        return index < 0 ? undefined : index;
      },
      tokenizer: parseCitation,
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

export function lexMarkdown(text: string, agentMessage = false): Token[] {
  if (!agentMessage || !text.includes("\uE200")) return markdownParser.lexer(text);
  const tokens = agentParser.lexer(text);
  const sources = new Map<string, number>();
  agentParser.walkTokens(tokens, (token) => {
    if (token.type !== "citation") return;
    const citation = token as CitationToken;
    citation.numbers = citation.sources.map((source) => {
      if (!sources.has(source)) sources.set(source, sources.size + 1);
      return sources.get(source)!;
    });
  });
  return tokens;
}
