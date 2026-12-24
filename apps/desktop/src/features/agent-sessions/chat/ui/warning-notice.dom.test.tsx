import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import type { Root } from "react-dom/client";
import type {
  AgentActivityItemDto,
  AgentSessionKeyDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { JSDOM } from "jsdom";

if (process.env.SVODE_WARNING_NOTICE_DOM !== "1") {
  test("warning notice DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_WARNING_NOTICE_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id='app'></div></body></html>",
    { url: "http://localhost/", pretendToBeVisual: true },
  );
  installDomGlobals(dom);
  const { createRoot } = await import("react-dom/client");
  const { mockNativeIpc } = await import("@/platform/native/testing");
  const reads: string[] = [];
  let resolveDetail: (value: unknown) => void;
  mockNativeIpc((command, args) => {
    if (command === "agent_runtime_detail") {
      reads.push((args as { itemId: string }).itemId);
      return new Promise((resolve) => {
        resolveDetail = resolve;
      });
    }
    throw new Error(`unexpected command ${command}`);
  });

  const m = await import("@/paraglide/messages.js");
  const { setLocale } = await import("@/paraglide/runtime");
  setLocale("en", { reload: false });
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ChatTimeline } = await import("./chat-timeline");

  const key: AgentSessionKeyDto = {
    agent: "codex",
    namespace: "native",
    sessionId: "s1",
  };

  function item(
    id: string,
    turnId: string,
    kind: Record<string, unknown>,
    summary = "",
  ): AgentActivityItemDto {
    return {
      id,
      turnId,
      status: null,
      summary,
      hasDetail: false,
      ...kind,
    } as AgentActivityItemDto;
  }

  const warning = (id: string, turnId: string, text: string) =>
    item(id, turnId, { kind: "warning" }, text);
  const ended = (id: string, turnId: string) =>
    item(id, turnId, {
      kind: "turn_outcome",
      reason: "end_turn",
      durationMs: 5,
    });

  /** The first turn of a Codex session, ended with a warning on the way. */
  const first = [
    item("u1", "t1", { kind: "user_message", segments: [] }, "Hello"),
    warning("w1", "t1", "Model metadata for `mock-model` not found."),
    item("m1", "t1", { kind: "agent_message", media: [] }, "Hi"),
    ended("o1", "t1"),
  ];
  /** A second turn whose agent warned twice the same way. */
  const second = [
    item("u2", "t2", { kind: "user_message", segments: [] }, "Again"),
    warning("w2", "t2", "Reconnecting... 1/5"),
    warning("w3", "t2", "Reconnecting... 1/5"),
  ];

  function snapshot(
    items: AgentActivityItemDto[],
    turn: { turnId: string | null; phase: "none" | "running" },
  ): AgentSessionSnapshotDto {
    return {
      seq: 1,
      session: key,
      connection: "ready",
      turn: {
        ...turn,
        lastOutcome: turn.phase === "none" ? "end_turn" : null,
        status: {
          state: "running",
          source: "svode_runtime",
          confidence: "exact",
        },
      },
      items,
      pending: null,
      history: { source: "live", available: true, truncatedItems: null },
      writer: "acp",
      settings: [],
      commands: [],
      usage: null,
      title: null,
    } as unknown as AgentSessionSnapshotDto;
  }

  let root: Root | null = null;
  async function render(value: AgentSessionSnapshotDto) {
    if (!root) {
      const container = document.createElement("div");
      document.body.append(container);
      root = createRoot(container);
    }
    const target = root;
    await act(async () => {
      target.render(
        <TooltipProvider>
          <ChatTimeline session={key} snapshot={value} />
        </TooltipProvider>,
      );
    });
  }

  /** The rows of the timeline, in order. */
  const rows = () =>
    Array.from(
      document.querySelector("[data-slot='message-scroller-content']")
        ?.children ?? [],
    ).filter((row) => row.textContent?.trim());
  const texts = () => rows().map((row) => row.textContent?.trim() ?? "");

  const steps = () =>
    Array.from(
      document.querySelectorAll<HTMLButtonElement>(
        'button[data-slot="trace-collapsible-trigger"]',
      ),
    );
  const live = (items: AgentActivityItemDto[]) =>
    render(snapshot([second[0], ...items], { turnId: "t2", phase: "running" }));

  test("Trace follows the live edge while manual choices survive later updates", async () => {
    const thought = item("r", "t2", { kind: "reasoning" }, "Exploring");
    const error = item("e", "t2", { kind: "error" }, "Offline");
    try {
      await live([thought]);
      const [reasoning] = steps();
      expect(reasoning.textContent).toBe(m.sessions_chat_reasoning_live());
      expect(reasoning.getAttribute("aria-expanded")).toBe("true");
      expect(texts()).toContain(m.sessions_chat_reasoning_live() + "Exploring");
      await live([thought, error]);
      expect(reasoning.textContent).toBe(m.sessions_chat_reasoning());
      expect(reasoning.getAttribute("aria-expanded")).toBe("false");
      const failure = steps()[1];
      expect(failure.querySelector(".text-destructive")).toBeTruthy();
      expect(failure.getAttribute("aria-expanded")).toBe("true");
      expect(texts()).toContain(m.sessions_chat_notice_error() + "Offline");
      await act(async () => {
        reasoning.click();
        failure.click();
      });
      await live([thought, error, ...second.slice(1)]);
      expect(
        steps().map((button) => button.getAttribute("aria-expanded")),
      ).toEqual(["true", "false", "false"]);
    } finally {
      await unmount();
    }
  });

  test("single and nested calls load only the opened detail, independent of the group", async () => {
    const tool = (id: string, summary: string, status: string) =>
      item(
        id,
        "t2",
        {
          kind: "tool_call",
          tool: "read",
          media: [],
          locations: [],
          mcpCalls: [],
          status,
        },
        summary,
      );
    const single = tool("a", "", "completed");
    const calls = [
      single,
      item("p", "t2", {
        kind: "interaction",
        request: "permission",
        state: "answered",
        toolCallId: "a",
        option: "Allow",
        declined: false,
      }),
      tool("b", "Read file", "in_progress"),
    ];
    try {
      await live([tool("a", "", "pending")]);
      expect(
        steps()[0].querySelector("[aria-label]")?.getAttribute("aria-label"),
      ).toBe(m.sessions_chat_tool_pending());
      expect(steps()).toHaveLength(1);
      expect(steps()[0].textContent).toBe(m.sessions_chat_tool_untitled());
      expect(steps()[0].getAttribute("aria-expanded")).toBe("false");
      await live(calls);
      const [group, firstCall, lastCall] = steps();
      expect(group.textContent).toBe(
        m.sessions_chat_tools({ count: 2 }) + "Read file",
      );
      expect(group.getAttribute("aria-expanded")).toBe("true");
      expect(firstCall.textContent).toContain("Allow");
      expect(
        firstCall.querySelector("[aria-label]")?.getAttribute("aria-label"),
      ).toBe(m.sessions_chat_tool_completed());
      expect(
        lastCall.querySelector("[aria-label]")?.getAttribute("aria-label"),
      ).toBe(m.sessions_chat_tool_running());
      await act(async () => {
        await Bun.sleep(10);
      });
      expect(reads).toEqual([]);
      await act(async () => lastCall.click());
      expect(document.querySelector('[aria-busy="true"]')).toBeTruthy();
      await act(async () => {
        await Bun.sleep(10);
      });
      expect(reads).toEqual(["b"]);
      await act(async () =>
        resolveDetail({
          outcome: "available",
          blocks: [
            { type: "excerpt", head: "start", tail: "end", omittedChars: 20 },
          ],
        }),
      );
      expect(document.body.textContent).toContain(
        m.sessions_chat_detail_omitted({ count: "20" }),
      );
      expect(firstCall.getAttribute("aria-expanded")).toBe("false");
      await live([...calls, second[1]]);
      expect(group.getAttribute("aria-expanded")).toBe("false");
      await act(async () => group.click());
      expect(steps()[2].getAttribute("aria-expanded")).toBe("false");
      await act(async () => steps()[1].click());
      await act(async () => {
        await Bun.sleep(10);
      });
      expect(reads).toEqual(["b", "a"]);
      await act(async () =>
        resolveDetail({ outcome: "unavailable", reason: "released" }),
      );
      expect(document.body.textContent).toContain(
        m.sessions_chat_detail_released(),
      );
      await live([tool("c", "Edit file", "failed")]);
      expect(
        steps()[0].querySelector("[aria-label]")?.getAttribute("aria-label"),
      ).toBe(m.sessions_chat_tool_failed());
      await act(async () => steps()[0].click());
      await act(async () => {
        await Bun.sleep(10);
      });
      expect(reads).toEqual(["b", "a", "c"]);
      await act(async () =>
        resolveDetail({
          outcome: "available",
          blocks: [
            { type: "diff", path: "file.md", oldText: "old", newText: "new" },
          ],
        }),
      );
      expect(document.body.textContent).toContain("file.md");
    } finally {
      await unmount();
    }
  });

  test("a warning is a row titled Warning without the error colour that opens to its text", async () => {
    try {
      await render(
        snapshot([...first, ...second], { turnId: "t2", phase: "running" }),
      );
      const title = m.sessions_chat_notice_warning();
      const repeated = `${title}${m.sessions_chat_repeats({ count: 2 })}`;
      const shown = texts();
      expect(
        shown.slice(shown.indexOf("Again"), shown.indexOf("Again") + 2),
      ).toEqual(["Again", repeated]);
      const row = rows().find((candidate) =>
        candidate.textContent?.trim().startsWith(title),
      )!;
      expect(row.querySelector(".text-destructive")).toBe(null);
      expect(row.textContent).not.toContain("Reconnecting");

      const trigger = row.querySelector("button")!;
      await act(async () => {
        trigger.dispatchEvent(
          new window.MouseEvent("click", { bubbles: true }),
        );
      });
      expect(row.textContent).toContain("Reconnecting... 1/5");
      expect(row.querySelector(".text-destructive")).toBe(null);
    } finally {
      await unmount();
    }
  });

  test("a turn with only warnings is not failed in the rail or by an outcome marker", async () => {
    try {
      await render(
        snapshot([...first, ...second, ended("o2", "t2")], {
          turnId: "t2",
          phase: "none",
        }),
      );
      expect(texts()).not.toContain(m.sessions_chat_outcome_error());
      const rail = document.querySelector<HTMLElement>(
        `nav[aria-label='${m.sessions_chat_turns()}']`,
      )!;
      const ticks = Array.from(
        rail.querySelectorAll<HTMLElement>("[data-active]"),
      ).map((tick) => tick.getAttribute("data-state"));
      expect(ticks).toEqual(["done", "done"]);
      expect(rail.textContent).not.toContain(m.sessions_chat_turn_failed());
    } finally {
      await unmount();
    }
  });

  async function unmount() {
    const target = root;
    root = null;
    if (target) await act(async () => target.unmount());
    document.body.innerHTML = "";
  }
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
    customElements: dom.window.customElements,
    DOMRect: dom.window.DOMRect,
    Document: dom.window.Document,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    PointerEvent: dom.window.MouseEvent,
    ShadowRoot: dom.window.ShadowRoot,
    SVGElement: dom.window.SVGElement,
    ResizeObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
    },
    document: dom.window.document,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    navigator: dom.window.navigator,
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    window: dom.window,
  };
  for (const [key, value] of Object.entries(values)) {
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
}
