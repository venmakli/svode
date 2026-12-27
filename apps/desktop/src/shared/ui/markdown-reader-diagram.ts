import { useEffect, useState } from "react";
import { mermaid } from "@streamdown/mermaid";
import { parseMarkdownIntoBlocks } from "streamdown";
import { markdownFences } from "@/shared/lib/markdown-fences";

export type DiagramSource =
  | "growing"
  | "complete"
  | "incomplete"
  | "refreshing";
export interface DiagramSnapshot {
  xml: string;
  width: number;
  height: number;
}

export type DiagramTheme = "light" | "dark";

/** Match the reader's block position before it repairs the unfinished tail. */
export function diagramBlocks(markdown: string) {
  const diagrams = new Map<number, { source: string; closedLine: boolean }>();
  if (!markdown.includes("mermaid")) return diagrams;
  const blocks = parseMarkdownIntoBlocks(markdown);
  let index = 0;
  let start = 0;
  let previous = 0;
  let carriageReturns = 0;
  for (const fence of markdownFences(markdown)) {
    if (fence.language !== "mermaid") continue;
    // Streamdown normalizes CRLF, whereas the clipboard keeps the author's bytes.
    carriageReturns +=
      markdown.slice(previous, fence.start).match(/\r\n/g)?.length ?? 0;
    previous = fence.start;
    const position = fence.start - carriageReturns;
    while (start < position && index < blocks.length)
      start += blocks[index++].length;
    if (start === position) {
      diagrams.set(index, {
        source: markdown.slice(fence.body, fence.bodyEnd).replace(/\r?\n$/, ""),
        closedLine: fence.closedLine,
      });
    }
  }
  return diagrams;
}

let sequence = 0;

async function renderDiagram(source: string, theme: DiagramTheme) {
  // Mermaid measures labels in the document. Refuse external resources and
  // diagram-supplied configuration before that step, not just on the result.
  const unsafe =
    /^\s*---\s*$|%%\s*\{|<\/?(?!br\s*\/?>)[a-z!]|@import|url\s*\(|["']?img["']?\s*:|!\[.*?\]\(|\b(?:https?:\/\/|javascript:|data:image\/|file:\/\/)/im;
  if (unsafe.test(source)) {
    throw new Error("Unsafe diagram");
  }
  const renderer = mermaid.getMermaid({
    securityLevel: "strict",
    theme: theme === "dark" ? "dark" : "default",
    htmlLabels: false,
    flowchart: { htmlLabels: false },
  });
  const { svg } = await renderer.render(`reader-diagram-${++sequence}`, source);
  const root = new DOMParser().parseFromString(
    svg,
    "image/svg+xml",
  ).documentElement;
  if (
    root.localName !== "svg" ||
    root.querySelector("script, foreignObject, image, iframe, animate, set")
  ) {
    throw new Error("Invalid diagram");
  }
  // Keep local marker references used by arrows, never an external paint server.
  const external = /@import|url\s*\(\s*(?!#)|\\/i;
  for (const style of root.querySelectorAll("style")) {
    if (external.test(style.textContent ?? "")) throw new Error("Unsafe style");
  }
  for (const node of [root, ...root.querySelectorAll("*")]) {
    for (const name of node.getAttributeNames()) {
      if (
        /^on|href$/i.test(name) ||
        external.test(node.getAttribute(name) ?? "")
      )
        node.removeAttribute(name);
    }
  }
  root.removeAttribute("style");
  // Serialize before adoption into the chat DOM. Later mutations and theme
  // changes cannot alter the independent image opened by the reader.
  const box = root
    .getAttribute("viewBox")
    ?.trim()
    .split(/[\s,]+/)
    .map(Number);
  if (
    !box ||
    box.length !== 4 ||
    !box.every(Number.isFinite) ||
    box[2] <= 0 ||
    box[3] <= 0
  ) {
    throw new Error("Missing diagram dimensions");
  }
  const width = Math.ceil(box[2]);
  const height = Math.ceil(box[3]);
  root.setAttribute("width", String(width));
  root.setAttribute("height", String(height));
  root.setAttribute(
    "style",
    theme === "dark" ? "background:#1f2020" : "background:white",
  );
  const snapshot = { width, height, xml: root.outerHTML };
  root.removeAttribute("style");
  root.setAttribute("width", "100%");
  root.setAttribute("height", "100%");
  root.setAttribute("preserveAspectRatio", "xMidYMid meet");
  return { svg: root, snapshot };
}

export function useDiagram(
  source: string | null,
  theme: DiagramTheme,
  ready: boolean,
) {
  const [result, setResult] = useState<{
    source: string;
    theme: DiagramTheme;
    svg: Awaited<ReturnType<typeof renderDiagram>> | null;
  } | null>(null);
  // A refresh may keep a confirmed preview on screen, but cannot start
  // a render from an unverified source or grant access to actions.
  const matching = result?.source === source && result.theme === theme;
  useEffect(() => {
    if (!ready || matching || !source) return;
    let active = true;
    renderDiagram(source, theme).then(
      (svg) => {
        if (active) setResult({ source, theme, svg });
      },
      () => {
        if (active) setResult({ source, theme, svg: null });
      },
    );
    return () => {
      active = false;
    };
  }, [source, theme, ready, matching]);
  return matching ? result.svg : undefined;
}
