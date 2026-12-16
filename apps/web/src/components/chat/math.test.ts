import type { Token, Tokens } from "marked";
import { describe, expect, it } from "vitest";
import { lexMarkdown, trimAutolinkUrl } from "./math";

function collectLinks(tokens: readonly Token[], out: Tokens.Link[] = []): Tokens.Link[] {
  for (const token of tokens) {
    if (token.type === "link") out.push(token as Tokens.Link);
    if ("tokens" in token && Array.isArray(token.tokens)) collectLinks(token.tokens, out);
    if (token.type === "list" && "items" in token && Array.isArray(token.items)) {
      for (const item of token.items) {
        if (Array.isArray(item.tokens)) collectLinks(item.tokens, out);
      }
    }
    if (token.type === "table" && "header" in token && "rows" in token) {
      for (const cell of token.header as { tokens: Token[] }[]) collectLinks(cell.tokens, out);
      for (const row of token.rows as { tokens: Token[] }[][]) {
        for (const cell of row) collectLinks(cell.tokens, out);
      }
    }
  }
  return out;
}

describe("bare URL autolinking", () => {
  it("stops before CJK punctuation and CJK prose instead of swallowing the whole sentence", () => {
    const cases: [string, string[]][] = [
      ["查看 https://example.com，这里有一整句话。", ["https://example.com"]],
      ["访问 https://example.com/path/to/page。接下来我们做下一步。", ["https://example.com/path/to/page"]],
      ["（见 https://example.com/docs）后面的话", ["https://example.com/docs"]],
      ["【https://example.com/docs】后面的话", ["https://example.com/docs"]],
      ["「https://example.com/docs」后面的话", ["https://example.com/docs"]],
      ["打开 https://example.com/path（中文说明）然后继续", ["https://example.com/path"]],
      ["去 https://github.com/EveningStudy/verre/releases下载最新版本", ["https://github.com/EveningStudy/verre/releases"]],
      ["打开 http://127.0.0.1:5208/，然后测试。", ["http://127.0.0.1:5208/"]],
      ["请看 www.example.com/path，这里有一整句话。", ["http://www.example.com/path"]],
      ["参考 https://example.com/a、https://example.org/b 两个地址", ["https://example.com/a", "https://example.org/b"]],
      ["1. 打开 https://console.cloud.google.com/apis/credentials，创建 OAuth 客户端 ID。", ["https://console.cloud.google.com/apis/credentials"]],
      ["- 文档地址：https://docs.example.com/guide（中文版），请先阅读。", ["https://docs.example.com/guide"]],
    ];

    for (const [markdown, expected] of cases) {
      const links = collectLinks(lexMarkdown(markdown)).map((link) => link.href);
      expect(links, markdown).toEqual(expected);
    }
  });

  it("handles adjacent ASCII delimiters, Markdown emphasis, and balanced parentheses", () => {
    const cases: [string, string[]][] = [
      ["(https://example.com/a)后面还有一整句话", ["https://example.com/a"]],
      ["(https://en.wikipedia.org/wiki/Rust_(programming_language))后面", ["https://en.wikipedia.org/wiki/Rust_(programming_language)"]],
      ["https://example.com/foo(括号说明)", ["https://example.com/foo"]],
      ["[https://example.com/a]后面还有一整句话", ["https://example.com/a"]],
      ["https://example.com/a?x[0]=1，后面", ["https://example.com/a?x[0]=1"]],
      ['"https://example.com/a"后面还有一整句话', ["https://example.com/a"]],
      ["https://example.com/a`代码`后面", ["https://example.com/a"]],
      ["https://example.com/a**加粗**后面", ["https://example.com/a"]],
      ["https://example.com/a~~删除~~后面", ["https://example.com/a"]],
      ["https://example.com/a,后面还有一整句话", ["https://example.com/a"]],
      ["https://example.com/a?x=1&y=2#sec-1，继续", ["https://example.com/a?x=1&y=2#sec-1"]],
      ["https://example.com/a&quot;后面", ["https://example.com/a"]],
      ["联系 foo@example.com，然后回复", ["mailto:foo@example.com"]],
      ["mailto:foo@example.com，然后回复", ["mailto:foo@example.com"]],
    ];

    for (const [markdown, expected] of cases) {
      const links = collectLinks(lexMarkdown(markdown)).map((link) => link.href);
      expect(links, markdown).toEqual(expected);
    }
  });

  it("preserves explicit Markdown links, angle-bracket links, and percent-encoded URLs", () => {
    expect(collectLinks(lexMarkdown("[人工智能](https://zh.wikipedia.org/wiki/人工智能)")).map((l) => l.href)).toEqual([
      "https://zh.wikipedia.org/wiki/人工智能",
    ]);
    expect(collectLinks(lexMarkdown("<https://zh.wikipedia.org/wiki/人工智能>")).map((l) => l.href)).toEqual([
      "https://zh.wikipedia.org/wiki/人工智能",
    ]);
    expect(
      collectLinks(lexMarkdown("见 https://zh.wikipedia.org/wiki/%E4%BA%BA%E5%B7%A5%E6%99%BA%E8%83%BD，维基百科")).map(
        (l) => l.href,
      ),
    ).toEqual(["https://zh.wikipedia.org/wiki/%E4%BA%BA%E5%B7%A5%E6%99%BA%E8%83%BD"]);
    expect(collectLinks(lexMarkdown("https://。不是链接"))).toEqual([]);
    expect(trimAutolinkUrl("https://example.com/a_(b)).")).toBe("https://example.com/a_(b)");
  });
});
