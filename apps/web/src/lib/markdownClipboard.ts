import { copyText } from "./utils";

export type TableCopyFormat = "markdown" | "csv" | "html";

function cellText(cell: Element) {
  return (cell.textContent ?? "").replace(/\s+/g, " ").trim();
}

function tableRows(table: HTMLTableElement) {
  const head = [...table.querySelectorAll("thead tr")].map((row) =>
    [...row.querySelectorAll("th, td")].map((cell) => ({
      text: cellText(cell),
      align: (cell as HTMLElement).style.textAlign || "",
    })),
  );
  const body = [...table.querySelectorAll("tbody tr")].map((row) =>
    [...row.querySelectorAll("th, td")].map((cell) => cellText(cell)),
  );
  if (head.length === 0) {
    const all = [...table.querySelectorAll("tr")].map((row) =>
      [...row.querySelectorAll("th, td")].map((cell) => cellText(cell)),
    );
    const [first, ...rest] = all;
    return {
      header: (first ?? []).map((text) => ({ text, align: "" })),
      rows: rest,
    };
  }
  return { header: head[0] ?? [], rows: body };
}

export function serializeTableToMarkdown(table: HTMLTableElement): string {
  const { header, rows } = tableRows(table);
  const cols = Math.max(header.length, ...rows.map((r) => r.length), 0);
  if (cols === 0) return "";
  const escape = (text: string) => text.replace(/\|/g, "\\|").replace(/\r?\n/g, " ");
  const pad = (cells: string[]) => Array.from({ length: cols }, (_, i) => escape(cells[i] ?? ""));
  const headLine = `| ${pad(header.map((c) => c.text)).join(" | ")} |`;
  const sepLine = `| ${Array.from({ length: cols }, (_, i) => {
    const align = header[i]?.align;
    if (align === "center") return ":---:";
    if (align === "right") return "---:";
    if (align === "left") return ":---";
    return "---";
  }).join(" | ")} |`;
  const bodyLines = rows.map((row) => `| ${pad(row).join(" | ")} |`);
  return [headLine, sepLine, ...bodyLines].join("\n");
}

export function serializeTableToCsv(table: HTMLTableElement): string {
  const { header, rows } = tableRows(table);
  const all = header.length > 0 ? [header.map((c) => c.text), ...rows] : rows;
  const numeric = /^[+-]?(?:\d+\.?\d*|\.\d+)$/;
  const neutralize = (value: string) =>
    /^[=+\-@\t\r]/.test(value) && !numeric.test(value) ? `'${value}` : value;
  const escape = (raw: string) => {
    const value = neutralize(raw);
    return /[",\r\n]/.test(value) ? `"${value.replace(/"/g, '""')}"` : value;
  };
  return all.map((row) => row.map(escape).join(",")).join("\r\n");
}

export function serializeTableToHtml(table: HTMLTableElement): string {
  const { header, rows } = tableRows(table);
  const esc = (text: string) =>
    text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
  const thead =
    header.length > 0
      ? `<thead><tr>${header.map((c) => `<th>${esc(c.text)}</th>`).join("")}</tr></thead>`
      : "";
  const tbody =
    rows.length > 0
      ? `<tbody>${rows.map((row) => `<tr>${row.map((cell) => `<td>${esc(cell)}</td>`).join("")}</tr>`).join("")}</tbody>`
      : "";
  return `<table>${thead}${tbody}</table>`;
}

export async function copyTable(table: HTMLTableElement, format: TableCopyFormat): Promise<boolean> {
  if (format === "markdown") return copyText(serializeTableToMarkdown(table));
  if (format === "csv") return copyText(serializeTableToCsv(table));
  const html = serializeTableToHtml(table);
  const plain = serializeTableToMarkdown(table);
  if (typeof ClipboardItem !== "undefined" && navigator.clipboard?.write) {
    try {
      await navigator.clipboard.write([
        new ClipboardItem({
          "text/html": new Blob([`<meta charset="utf-8">${html}`], { type: "text/html" }),
          "text/plain": new Blob([plain], { type: "text/plain" }),
        }),
      ]);
      return true;
    } catch {
      // Fall through to plain text HTML copy.
    }
  }
  return copyText(html);
}
