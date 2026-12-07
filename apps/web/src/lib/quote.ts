/** Turns selected message text into a Markdown blockquote. Lines are kept as selected, including
 * indentation, trailing spaces and blank lines inside the selection, so quoted code keeps its shape. */
export function quoteMarkdown(selected: string): string {
  const lines = selected.replace(/\r\n?/g, "\n").split("\n");
  while (lines.length && !lines[0]!.trim()) lines.shift();
  while (lines.length && !lines.at(-1)!.trim()) lines.pop();
  return lines.map((line) => (line.trim() ? `> ${line}` : ">")).join("\n");
}

/** Inserts a block such as a quote between `start` and `end`, on lines of its own with a blank line
 * around it, and returns the caret position at the start of the paragraph after it. */
export function insertBlock(text: string, start: number, end: number, block: string): { text: string; caret: number } {
  const before = text.slice(0, start);
  const after = text.slice(end);
  const lead = before === "" || before.endsWith("\n\n") ? "" : before.endsWith("\n") ? "\n" : "\n\n";
  const tail = after.startsWith("\n\n") ? "" : after.startsWith("\n") ? "\n" : "\n\n";
  const head = before + lead + block;
  return { text: head + tail + after, caret: head.length + 2 };
}
