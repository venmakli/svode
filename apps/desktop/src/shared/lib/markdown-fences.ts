/** Fences in the original text, before any completion of streaming Markdown. */
export function* markdownFences(text: string) {
  let open:
    | { mark: string; language: string; start: number; body: number }
    | undefined;
  const markers = /^ {0,3}(`{3,}|~{3,})([^\r\n]*)(\r?\n|$)/gm;
  for (const match of text.matchAll(markers)) {
    const [line, mark, rest, newline] = match;
    const end = match.index + line.length;
    if (!open) {
      if (mark[0] === "`" && rest.includes("`")) continue;
      open = {
        mark,
        language: rest.trim().split(/\s/, 1)[0],
        start: match.index,
        body: end,
      };
    } else if (mark.startsWith(open.mark) && /^[ \t]*$/.test(rest)) {
      yield { ...open, bodyEnd: match.index, end, closedLine: !!newline };
      open = undefined;
    }
  }
  if (open)
    yield {
      ...open,
      bodyEnd: text.length,
      end: text.length,
      closedLine: false,
    };
}

/** Preserve every line, including blank lines and the final partial line. */
export function* markdownLines(text: string) {
  const fences = markdownFences(text);
  let fence = fences.next().value;
  let start = 0;
  for (const line of text.split(/(?<=\n)/)) {
    if (fence && start >= fence.end) fence = fences.next().value;
    yield { line, fenced: !!fence && start >= fence.start };
    start += line.length;
  }
}
