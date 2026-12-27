import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

// Mermaid binds DOMPurify to the window it finds when it loads, so the reader
// is imported only after the DOM globals exist, in a process of its own.
if (process.env.SVODE_MARKDOWN_READER_MERMAID_DOM !== "1") {
  test("Markdown reader Mermaid DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_MARKDOWN_READER_MERMAID_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 60_000);
} else {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://localhost/",
    pretendToBeVisual: true,
  });
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    HTMLElement: dom.window.HTMLElement,
    SVGElement: dom.window.SVGElement,
    Element: dom.window.Element,
    Node: dom.window.Node,
    Event: dom.window.Event,
    MouseEvent: dom.window.MouseEvent,
    DOMParser: dom.window.DOMParser,
    CSSStyleSheet: dom.window.CSSStyleSheet,
    MutationObserver: dom.window.MutationObserver,
    IntersectionObserver: class {
      constructor(
        private readonly callback: (
          entries: { isIntersecting: boolean }[],
          observer: unknown,
        ) => void,
      ) {}
      disconnect() {}
      observe() {
        this.callback([{ isIntersecting: true }], this);
      }
      takeRecords() {
        return [];
      }
      unobserve() {}
    },
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    Object.defineProperty(globalThis, key, {
      configurable: true,
      writable: true,
      value,
    });
  }
  // JSDOM has no layout; Mermaid only needs some text size to place labels.
  Object.assign(dom.window.SVGElement.prototype, {
    getBBox: () => ({ x: 0, y: 0, width: 40, height: 16 }),
    getComputedTextLength: () => 40,
  });

  const { MarkdownReader } = await import("./markdown-reader");
  const policy = {};

  async function renderReader(content: string, policy = {}) {
    const container = dom.window.document.createElement("div");
    dom.window.document.body.append(container);
    const root = createRoot(container);
    await act(async () => {
      root.render(<MarkdownReader content={content} policy={policy} />);
    });
    return {
      container,
      async rerender() {
        await act(async () => {
          root.render(<MarkdownReader content={content} policy={policy} />);
        });
      },
      async unmount() {
        await act(async () => root.unmount());
        container.remove();
      },
    };
  }

  async function waitFor<T>(read: () => T | null | undefined): Promise<T> {
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const value = read();
      if (value) return value;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 25));
      });
    }
    throw new Error("Timed out waiting for the Mermaid block");
  }

  const hostileDiagram = [
    "```mermaid",
    "flowchart TD",
    '  A["<span onmouseover=alert(1)>hover</span> <a href=javascript:alert(2)>link</a> <script>alert(3)</script>"] --> B',
    "  click A readerCallback",
    '  click B href "javascript:alert(4)"',
    "```",
  ].join("\n");

  test("Mermaid draws a diagram without click handlers or HTML from its description", async () => {
    const calls: string[] = [];
    Object.assign(dom.window, {
      readerCallback: () => calls.push("callback"),
    });
    const reader = await renderReader(hostileDiagram);

    try {
      const svg = await waitFor(() =>
        reader.container.querySelector('[data-streamdown="mermaid"] svg'),
      );
      const elements = [svg, ...Array.from(svg.querySelectorAll("*"))];

      expect(
        elements.flatMap((element) =>
          element
            .getAttributeNames()
            .filter((name) => /^on/i.test(name) || /href$/i.test(name)),
        ),
      ).toEqual([]);
      expect(svg.querySelector("script")).toBeNull();
      expect(svg.outerHTML.includes("javascript:")).toBe(false);
      expect(svg.outerHTML.includes("alert(")).toBe(false);
      expect(
        Array.from(svg.querySelectorAll(".nodeLabel")).map(
          (label) => label.textContent,
        ),
      ).toEqual(["hover link ", "B"]);

      // The click directives were read, yet nothing is bound to them.
      expect(svg.querySelectorAll(".node.clickable").length).toBe(2);
      for (const node of Array.from(svg.querySelectorAll(".node"))) {
        await act(async () => {
          node.dispatchEvent(
            new dom.window.MouseEvent("click", { bubbles: true }),
          );
        });
      }
      expect(calls).toEqual([]);
      expect(dom.window.location.href).toBe("http://localhost/");
    } finally {
      await reader.unmount();
    }
  });

  test("Mermaid follows the app theme applied on the document root", async () => {
    const content = "```mermaid\nflowchart TD\n  A --> B\n```";
    const root = dom.window.document.documentElement;

    root.classList.add("light");
    const light = await renderReader(content);
    const lightSvg = await waitFor(() =>
      light.container.querySelector('[data-streamdown="mermaid"] svg'),
    );
    expect(lightSvg.outerHTML.toLowerCase().includes("#ececff")).toBe(true);

    await act(async () => {
      root.classList.replace("light", "dark");
    });
    const darkSvg = await waitFor(() => {
      const svg = light.container.querySelector(
        '[data-streamdown="mermaid"] svg',
      );
      return svg && !svg.outerHTML.toLowerCase().includes("#ececff")
        ? svg
        : null;
    });
    expect(darkSvg.outerHTML.toLowerCase().includes("#1f2020")).toBe(true);

    await light.unmount();
    root.classList.remove("dark");
  });

  test("Mermaid shows the source with the reason when the description does not parse", async () => {
    const source = 'flowchart TD\n  A["<img src=x onerror=alert(1)>"] -->';
    const reader = await renderReader(`\`\`\`mermaid\n${source}\n\`\`\``);

    try {
      const fallback = await waitFor(() =>
        reader.container.querySelector<HTMLElement>(
          '[data-streamdown="mermaid-block"] [data-markdown-reader-diagram-error]',
        ),
      );
      const reason = fallback.querySelector("p");
      expect(reason?.textContent).toBe(
        "The diagram could not be drawn: Parse error on line 4:",
      );
      expect(reason?.className.includes("text-destructive")).toBe(true);
      expect(fallback.querySelector("pre")?.textContent?.trimEnd()).toBe(
        source,
      );
      expect(fallback.querySelector("img")).toBeNull();
      expect(fallback.outerHTML.includes("red-")).toBe(false);
      expect(reader.container.textContent?.includes("Mermaid Error")).toBe(
        false,
      );
      expect(reader.container.querySelector("svg[id^='mermaid-']")).toBeNull();
    } finally {
      await reader.unmount();
    }
  });

  test("a wheel over a diagram scrolls the page instead of zooming the diagram", async () => {
    const reader = await renderReader(
      "```mermaid\nflowchart TD\n  A --> B\n```",
    );

    try {
      const svg = await waitFor(() =>
        reader.container.querySelector('[data-streamdown="mermaid"] svg'),
      );
      const wheel = new dom.window.WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        deltaY: 120,
      });
      await act(async () => {
        svg.dispatchEvent(wheel);
      });
      expect(wheel.defaultPrevented).toBe(false);
      const surface = reader.container.querySelector<HTMLElement>(
        '[data-streamdown="mermaid"] [role="application"]',
      );
      expect(surface?.style.transform).toBe("translate(0px, 0px) scale(1)");
    } finally {
      await reader.unmount();
    }
  });

  test("Mermaid offers copying its source and code blocks keep no controls", async () => {
    const reader = await renderReader(
      "```mermaid\nflowchart TD\n  A --> B\n```\n\n```ts\nconst value = 1;\n```",
    );

    try {
      const actions = await waitFor(() =>
        reader.container.querySelector(
          '[data-streamdown="mermaid-block-actions"]',
        ),
      );
      const buttons = Array.from(actions.querySelectorAll("button"));
      expect(buttons.length).toBe(1);
      expect(buttons[0]?.dataset.streamdown).toBe("code-block-copy-button");
      expect(buttons[0]?.title).toBe("Copy code");
      expect(
        reader.container.querySelectorAll(
          '[data-streamdown="code-block-copy-button"]',
        ).length,
      ).toBe(1);
    } finally {
      await reader.unmount();
    }
  });

  test("interactive code leaves diagrams and their actions with Streamdown", async () => {
    const reader = await renderReader(
      "~~~mermaid\nflowchart TD\n  A --> B\n~~~\n\n~~~\n  code\n~~~",
      { codeBlocks: { copy: true } },
    );
    try {
      const actions = await waitFor(() =>
        reader.container.querySelector('[data-streamdown="mermaid-block-actions"]'),
      );
      expect(actions.querySelectorAll("button").length).toBe(1);
      expect(actions.querySelector("button")?.title).toBe("Copy code");
      expect(reader.container.querySelectorAll('[data-slot="code-block"]').length).toBe(1);
      expect(reader.container.querySelector('[data-slot="code-block-code"]')?.textContent).toBe("  code");
      expect(reader.container.querySelectorAll('[data-slot="code-block-copy-button"]').length).toBe(1);
      expect(reader.container.querySelector('[data-streamdown="code-block"]')).toBeNull();
    } finally {
      await reader.unmount();
    }
  });

  test("answer previews use a single shell and a themed SVG with text labels", async () => {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    const render = (
      content: string,
      state: "growing" | "complete" | "incomplete" = "growing",
    ) =>
      act(async () => {
        root.render(
          <MarkdownReader
            content={content}
            policy={{
              codeBlocks: { copy: state === "complete", diagrams: state },
            }}
            stream={state === "growing" ? "growing" : "complete"}
          />,
        );
      });
    const opener = "Intro.\n\n~~~mermaid\nflowchart LR\n  Alpha --> Beta\n";
    const preview = "[data-markdown-reader-diagram] svg";
    const copy = '[data-slot="code-block-copy-button"]';
    try {
      await render(opener);
      expect(container.querySelector(copy)).toBeNull();
      for (const end of ["~~~", "~~~x\n", "```\n", "~~\n"]) {
        await render(opener + end);
        expect(container.querySelector(copy)).toBeNull();
        expect(container.querySelector(preview)).toBeNull();
      }
      const closed = opener + "~~~~\n";
      await render(closed);
      expect(container.querySelector(copy)).toBeTruthy();
      const svg = await waitFor(() => container.querySelector(preview));
      expect(svg.querySelector("foreignObject, image, a, script")).toBeNull();
      expect(
        Array.from(svg.querySelectorAll("text"), (node) => node.textContent),
      ).toContain("Alpha");
      expect(
        container.querySelector('[data-streamdown="mermaid-block"]'),
      ).toBeNull();
      await render(closed + "\nMore");
      expect(container.querySelector(preview)).toBe(svg);
      await act(async () => {
        document.documentElement.classList.add("dark");
      });
      const dark = await waitFor(() => {
        const next = container.querySelector(preview);
        return next !== svg ? next : null;
      });
      expect(dark.outerHTML).toContain("#1f2020");
      await render(
        '~~~mermaid\nflowchart TD\nA["Data: ready<br/>second"] --> B\n~~~\n',
      );
      const formatted = await waitFor(() => {
        const next = container.querySelector(preview);
        return next && next !== dark ? next : null;
      });
      expect(formatted.textContent).toContain("Data: ready");
      expect(formatted.textContent).toContain("second");
      expect(
        formatted.querySelector("[marker-end]")?.getAttribute("marker-end"),
      ).toStartWith("url(#");
      for (const invalid of [
        "~~~mermaid\n~~~",
        hostileDiagram,
        "~~~mermaid\nflowchart TD\nA -->\n~~~",
      ]) {
        await render(invalid, "complete");
        await waitFor(() =>
          container.querySelector("[data-markdown-reader-diagram-error]"),
        );
        expect(container.querySelector("pre")).toBeTruthy();
        expect(container.querySelector(preview)).toBeNull();
        expect(container.querySelector(copy) !== null).toBe(
          invalid.includes("flowchart"),
        );
      }
      await render(opener, "incomplete");
      expect(container.querySelector(copy)).toBeNull();
      expect(container.querySelector("pre")).toBeTruthy();
      await render(opener, "complete");
      await waitFor(() => container.querySelector(preview));
    } finally {
      await act(async () => root.unmount());
      container.remove();
      document.documentElement.classList.remove("dark");
    }
  });

  test("late theme and source renders never replace the active preview or its action", async () => {
    const { mermaid } = await import("@streamdown/mermaid");
    const renderer = mermaid.getMermaid();
    const original = renderer.render;
    const pending: Array<
      ReturnType<typeof Promise.withResolvers<{ svg: string }>>
    > = [];
    renderer.render = () => {
      const job = Promise.withResolvers<{ svg: string }>();
      pending.push(job);
      return job.promise;
    };
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    let opened = "";
    const render = (source: string) =>
      act(async () => {
        root.render(
          <MarkdownReader
            content={`~~~mermaid\n${source}\n~~~\n`}
            stream="growing"
            policy={{
              codeBlocks: {
                copy: false,
                diagrams: "growing",
                openDiagram: ({ xml }) => {
                  opened = xml;
                },
              },
            }}
          />,
        );
      });
    const preview = () =>
      container.querySelector<HTMLElement>("[data-markdown-reader-diagram]");
    const image = (label: string) => ({
      svg: `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 50"><text>${label}</text></svg>`,
    });
    try {
      await render("current");
      await act(async () => {
        document.documentElement.classList.toggle("dark");
      });
      await waitFor(() => pending[1]);
      await render("old");
      await render("current");
      expect(preview()).toBeNull();
      await act(async () => pending[3].resolve(image("current")));
      const svg = preview()!.firstChild;
      await act(async () => pending[0].resolve(image("obsolete")));
      expect(preview()!.firstChild).toBe(svg);
      await act(async () => pending[2].reject(new Error("obsolete")));
      expect(preview()!.firstChild).toBe(svg);
      await act(async () => preview()!.click());
      expect(opened).toContain(">current<");
      await act(async () => pending[1].resolve(image("obsolete")));
      expect(preview()!.firstChild).toBe(svg);
      expect(pending).toHaveLength(4);
    } finally {
      renderer.render = original;
      await act(async () => root.unmount());
      container.remove();
      document.documentElement.classList.remove("dark");
    }
  });

  // WebKit pulls a scrolled container back when a diagram SVG is re-inserted
  // near its end (DF-179), so an unchanged diagram keeps its element.
  test("rendering the reader again with the same text keeps the diagram SVG", async () => {
    const reader = await renderReader(
      "```mermaid\nflowchart TD\n  A --> B\n```",
    );

    try {
      const svg = await waitFor(() =>
        reader.container.querySelector('[data-streamdown="mermaid"] svg[id^="mermaid-"]'),
      );
      await reader.rerender();
      await reader.rerender();
      expect(
        reader.container.querySelector('[data-streamdown="mermaid"] svg[id^="mermaid-"]'),
      ).toBe(svg);
    } finally {
      await reader.unmount();
    }
  });

  // Agent text renders as a stream (DF-195): text written after a diagram
  // and the end of the turn leave its SVG in place.
  test("a streamed text keeps the diagram SVG as it grows and when it completes", async () => {
    const container = dom.window.document.createElement("div");
    dom.window.document.body.append(container);
    const root = createRoot(container);
    const render = (content: string, stream: "growing" | "complete") =>
      act(async () => {
        root.render(
          <MarkdownReader content={content} policy={policy} stream={stream} />,
        );
      });
    const diagram = "Intro.\n\n```mermaid\nflowchart TD\n  A --> B\n```";
    const selector = '[data-streamdown="mermaid"] svg[id^="mermaid-"]';

    try {
      await render(diagram, "growing");
      const svg = await waitFor(() => container.querySelector(selector));
      await render(`${diagram}\n\nTail`, "growing");
      await render(`${diagram}\n\nTail grows\n\nMore`, "growing");
      expect(container.querySelector(selector)).toBe(svg);
      await render(`${diagram}\n\nTail grows\n\nMore`, "complete");
      expect(container.querySelector(selector)).toBe(svg);
      expect(container.textContent?.includes("More")).toBe(true);
    } finally {
      await act(async () => root.unmount());
      container.remove();
    }
  });

  test("Streamdown keeps the diagram SVG when it is drawn again with new props", async () => {
    const { Streamdown } = await import("streamdown");
    const { mermaid } = await import("@streamdown/mermaid");
    const plugins = { mermaid };
    const content = "```mermaid\nflowchart TD\n  A --> B\n```";
    const container = dom.window.document.createElement("div");
    dom.window.document.body.append(container);
    const root = createRoot(container);
    // A new linkSafety object defeats the Streamdown memo on every render.
    const render = () =>
      act(async () => {
        root.render(
          <Streamdown
            mode="static"
            linkSafety={{ enabled: false }}
            plugins={plugins}
          >
            {content}
          </Streamdown>,
        );
      });

    try {
      await render();
      const svg = await waitFor(() =>
        container.querySelector('[data-streamdown="mermaid"] svg[id^="mermaid-"]'),
      );
      await render();
      await render();
      expect(container.querySelector('[data-streamdown="mermaid"] svg[id^="mermaid-"]')).toBe(
        svg,
      );
    } finally {
      await act(async () => root.unmount());
      container.remove();
    }
  });
}
