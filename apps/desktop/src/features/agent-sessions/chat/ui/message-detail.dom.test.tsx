import type { OpenHeldMedia } from "../hooks/use-media-opener";
import { expect, setSystemTime, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import type { Root } from "react-dom/client";
import type {
  AgentActivityItemDto,
  AgentDetailOutcomeDto,
  AgentSessionKeyDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { JSDOM } from "jsdom";

if (process.env.SVODE_MESSAGE_DETAIL_DOM !== "1") {
  test("message detail DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_MESSAGE_DETAIL_DOM: "1" },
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
  installDomGlobals(dom);
  const { createRoot } = await import("react-dom/client");

  const key: AgentSessionKeyDto = {
    agent: "claude-code",
    namespace: "native",
    sessionId: "s1",
  };
  /** How the runtime answers the next detail read of an item. */
  let answer: (itemId: string) => Promise<AgentDetailOutcomeDto> = () =>
    Promise.reject(new Error("no detail set"));
  const reads: string[] = [];
  const { mockNativeIpc } = await import("@/platform/native/testing");
  let forkIpc: (command: string, args: unknown) => unknown = () => { throw new Error("unexpected fork"); };
  mockNativeIpc((command, args) => {
    if (command === "agent_runtime_fork_session" || command === "agent_runtime_open_session") return forkIpc(command, args);
    if (command === "agent_runtime_detail") {
      const itemId = (args as { itemId: string }).itemId;
      reads.push(itemId);
      return answer(itemId);
    }
    throw new Error(`unexpected command ${command}`);
  });

  const m = await import("@/paraglide/messages.js");
  const { setLocale } = await import("@/paraglide/runtime");
  setLocale("en", { reload: false });
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const { ChatTimeline } = await import("./chat-timeline");

  const SUMMARY = "The answer starts here.";

  function text(value: string): AgentDetailOutcomeDto {
    return { outcome: "available", blocks: [{ type: "text", text: value }] };
  }

  /** The agent's message as a delta sends it: a new item, same summary. */
  function message(hasDetail = true): AgentActivityItemDto {
    return {
      id: "m1",
      turnId: "t1",
      status: "",
      summary: SUMMARY,
      hasDetail,
      kind: "agent_message",
      media: [],
    } as unknown as AgentActivityItemDto;
  }

  function snapshot(
    agentMessage: AgentActivityItemDto,
    live = true,
  ): AgentSessionSnapshotDto {
    return {
      seq: 1,
      session: key,
      connection: "ready",
      turn: live
        ? {
            turnId: "t1",
            phase: "running",
            lastOutcome: null,
            status: {
              state: "running",
              source: "svode_runtime",
              confidence: "exact",
            },
          }
        : {
            turnId: null,
            phase: "none",
            lastOutcome: "end_turn",
            status: {
              state: "idle",
              source: "svode_runtime",
              confidence: "exact",
            },
          },
      items: [
        {
          id: "user:t1",
          turnId: "t1",
          status: "completed",
          summary: "Explain",
          hasDetail: false,
          kind: "user_message",
          segments: [],
        },
        agentMessage,
        ...(live
          ? []
          : [
              {
                id: "outcome:t1",
                turnId: "t1",
                status: "completed",
                summary: "",
                hasDetail: false,
                kind: "turn_outcome",
                reason: "end_turn",
                durationMs: 3000,
              },
            ]),
      ],
      pending: null,
      history: { source: "live", available: true, truncatedItems: null },
      writer: "acp",
      settings: [],
      commands: [],
      usage: null,
      title: null,
    } as unknown as AgentSessionSnapshotDto;
  }

  const mounted: Root[] = [];
  const { ForkNavigationContext, SessionForkContext, useSessionFork } = await import("../hooks/use-session-fork");

  function branchSnapshot(): AgentSessionSnapshotDto {
    const idle = snapshot(message(false), false);
    return {
      ...idle,
      session: { ...key, projectPath: "/p" },
      forkEpoch: "epoch",
      items: idle.items.map(item => ({ ...item, forkAvailable: true })),
    };
  }

  function forkButtons(node: Element) {
    return node.querySelectorAll<HTMLButtonElement>(`button[aria-label="${m.sessions_chat_fork()}"]`);
  }

  function Timeline({ value }: { value: AgentSessionSnapshotDto }) {
    const fork = useSessionFork(value.session, value, true);
    return (
      <SessionForkContext.Provider value={fork}>
        <ChatTimeline session={value.session} snapshot={value} />
      </SessionForkContext.Provider>
    );
  }

  const { HeldMediaOpenerContext } = await import("../hooks/use-media-opener");

  async function mount(first: AgentSessionSnapshotDto, navigate?: (id: string) => void, open: OpenHeldMedia | null = null) {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    mounted.push(root);
    const render = (value: AgentSessionSnapshotDto) =>
      act(async () => {
        root.render(
          <ThemeProvider theme="light" setTheme={() => {}}>
            <TooltipProvider>
              <ForkNavigationContext.Provider value={navigate}>
                <HeldMediaOpenerContext.Provider value={open}>
                  <Timeline value={value} />
                </HeldMediaOpenerContext.Provider>
              </ForkNavigationContext.Provider>
            </TooltipProvider>
          </ThemeProvider>,
        );
      });
    await render(first);
    await wait(0);
    return { container, update: render };
  }

  async function unmountAll() {
    for (const root of mounted.splice(0)) {
      await act(async () => root.unmount());
    }
    document.body.replaceChildren();
    reads.length = 0;
  }

  function shownText(container: Element): string {
    return container.querySelector("[data-markdown-reader]")?.textContent ?? "";
  }

  test("fork is available on exact idle messages in both locales, independently of copy", async () => {
    try {
      const idle = branchSnapshot();
      const view = await mount(idle, () => {});
      expect(forkButtons(view.container)).toHaveLength(2);
      for (const disabled of [
        { writer: "pty" as const },
        { turn: snapshot(message(false)).turn },
        { pending: {} as NonNullable<AgentSessionSnapshotDto["pending"]> },
        { forkEpoch: undefined },
        { items: snapshot(message(false), false).items },
      ]) {
        await view.update({ ...idle, ...disabled });
        expect(forkButtons(view.container)).toHaveLength(0);
        expect(view.container.querySelector('[data-slot="message-copy-button"]')).toBeTruthy();
      }
      setLocale("ru", { reload: false });
      await view.update({ ...idle, items: idle.items.slice() });
      expect(forkButtons(view.container)[0].title).toBe("Продолжить в новом чате");
    } finally {
      setLocale("en", { reload: false });
      await unmountAll();
    }
  });

  test("one fork request fills an ordinary draft, retries only a known id and preserves a clear", async () => {
    const { sessionDraftKey, readComposerDraft, writeComposerDraft } = await import("../model/composer");
    const source = sessionDraftKey("s1");
    const target = sessionDraftKey("catalog:new");
    const draft = { parts: [{ type: "text" as const, text: "keep me" }] };
    writeComposerDraft(source, draft);
    const opened: string[] = [];
    let finish!: (value: unknown) => void;
    const calls: unknown[] = [];
    forkIpc = (command, args) => {
      calls.push([command, args]);
      if (command === "agent_runtime_open_session") return { outcome: "opened", session: { ...key, sessionId: "new" } };
      return new Promise(resolve => { finish = resolve; });
    };
    try {
      const view = await mount(branchSnapshot(), id => opened.push(id));
      const [user, agent] = forkButtons(view.container);
      await act(async () => { user.click(); agent.click(); });
      expect(calls).toHaveLength(1);
      expect(calls[0]).toMatchObject(["agent_runtime_fork_session", { itemId: "user:t1", seq: 1, forkEpoch: "epoch" }]);
      expect(view.container.querySelector('button[aria-busy="true"]')).toBeTruthy();
      await act(async () => finish({ outcome: "load_failed", sessionId: "catalog:new" }));
      expect(readComposerDraft(source)).toEqual(draft);
      expect(readComposerDraft(target)).toEqual({ parts: [{ type: "text", text: "Explain" }] });
      writeComposerDraft(target, null);
      const retry = Array.from(view.container.querySelectorAll("button")).find(el => el.textContent === m.sessions_chat_fork_retry())!;
      await act(async () => retry.click());
      expect(calls).toHaveLength(2);
      expect(calls[1]).toMatchObject(["agent_runtime_open_session", { sessionId: "catalog:new", intent: "send" }]);
      expect(opened).toEqual(["catalog:new"]);
      expect(readComposerDraft(target)).toBeNull();
    } finally {
      writeComposerDraft(source, null);
      writeComposerDraft(target, null);
      await unmountAll();
    }
  });

  test("refusal and unknown outcomes do not navigate, and a late success cannot reclaim focus", async () => {
    const opened: string[] = [];
    try {
      const view = await mount(branchSnapshot(), id => opened.push(id));
      for (const outcome of ["refused", "unknown", "history_mismatch"]) {
        forkIpc = () => ({ outcome });
        await act(async () => forkButtons(view.container)[1].click());
        expect(view.container.querySelector('[role="status"]')).toBeTruthy();
      }
      let finish!: (value: unknown) => void;
      forkIpc = () => new Promise(resolve => { finish = resolve; });
      await act(async () => forkButtons(view.container)[1].click());
      const next = branchSnapshot();
      await view.update({ ...next, session: { ...next.session, sessionId: "another" } });
      expect(forkButtons(view.container)).toHaveLength(2);
      expect(view.container.querySelector('button[aria-busy="true"]')).toBeNull();
      await act(async () => finish({ outcome: "opened", sessionId: "catalog:new", session: { ...key, sessionId: "new" } }));
      expect(opened).toEqual([]);
    } finally {
      await unmountAll();
    }
  });

  test("a collapsed history shows only visible day boundaries and restores them on expansion", async () => {
    try {
      setLocale("ru", { reload: false });
      setSystemTime(new Date(2026, 0, 1, 12));
      const history = snapshot(message(false), false);
      const [user, agent, end] = history.items;
      if (user.kind !== "user_message" || agent.kind !== "agent_message") throw new Error();
      const historyWithDates = {
        ...history,
        items: [
          { ...user, messageTimestampMs: +new Date(2025, 11, 30, 21, 54) },
          { ...agent, id: "middle", summary: "middle", messageTimestampMs: +new Date(2025, 11, 31, 23, 59) },
          { ...agent, messageTimestampMs: +new Date(2026, 0, 1, 10, 9) },
          end,
        ],
      };
      const view = await mount(historyWithDates);
      const times = () => Array.from(view.container.querySelectorAll("time"));
      const days = () => Array.from(view.container.querySelectorAll('[data-slot="marker"][data-variant="separator"]'), (marker) => marker.textContent);
      expect(days()).toEqual([expect.stringContaining("2025"), "Сегодня"]);
      const last = times()[1];
      expect(last.textContent).toBe("Сегодня, 10:09");
      expect(last.title).toContain("2026");
      expect(last.getAttribute("aria-label")).toBe(last.title);
      expect(last.closest('[data-slot="message-footer"]')?.querySelector('[data-slot="message-copy-button"]')).toBeTruthy();
      const toggle = view.container.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
      await act(async () => toggle.click());
      expect(days()).toEqual([expect.stringContaining("2025"), "Вчера", "Сегодня"]);
      expect(times()[2]).toBe(last);
      await act(async () => toggle.click());
      expect(days()).toHaveLength(2);
      setSystemTime(new Date(2026, 0, 2, 1));
      await act(async () => { window.dispatchEvent(new Event("focus")); });
      expect(last.textContent).toBe("Вчера, 10:09");
      await view.update(history);
      expect(days()).toEqual([]);
      expect(times()).toEqual([]);
      expect(view.container.querySelectorAll('[data-slot="message-copy-button"]')).toHaveLength(2);
      await view.update(historyWithDates);
      expect(days()).toEqual([expect.stringContaining("2025"), "Вчера"]);
    } finally {
      await unmountAll();
      setSystemTime();
      setLocale("en", { reload: false });
    }
  });

  test("a dated streaming message has a footer even without a copy action", async () => {
    try {
      const live = snapshot(message(false));
      const agent = live.items[1];
      if (agent.kind !== "agent_message") throw new Error();
      const view = await mount(live);
      expect(view.container.querySelectorAll('[data-slot="message-footer"]')).toHaveLength(1);
      await view.update({ ...live, items: [live.items[0], { ...agent, messageTimestampMs: Date.now() }] });
      const time = view.container.querySelector("time")!;
      expect(time.textContent).toStartWith("Today, ");
      expect(time.closest('[data-slot="message-footer"]')?.querySelector("button")).toBeNull();
    } finally {
      await unmountAll();
    }
  });

  function paragraphs(container: Element): HTMLParagraphElement[] {
    return Array.from(
      container.querySelectorAll<HTMLParagraphElement>(
        "[data-markdown-reader] p",
      ),
    );
  }

  test("a streamed message follows its detail during a series of deltas and shows the last detail after it", async () => {
    try {
      let full = SUMMARY;
      answer = async () => text(full);
      const view = await mount(snapshot(message()));
      expect(shownText(view.container)).toBe(SUMMARY);

      // Deltas every 50 ms, faster than the refresh interval: the summary
      // stays, only the detail grows.
      let during = "";
      for (let index = 1; index <= 12; index += 1) {
        full += `\n\nParagraph ${index}.`;
        await view.update(snapshot(message()));
        await wait(50);
        if (index === 8) during = shownText(view.container);
      }
      expect(during.includes("Paragraph 1.")).toBe(true);
      expect(during.includes("Paragraph 12.")).toBe(false);
      // Reads follow the interval, not every delta.
      expect(reads.length < 10).toBe(true);

      const first = paragraphs(view.container)[0];
      expect(first.closest(".typeset")).not.toBeNull();
      await wait(400);
      expect(shownText(view.container).includes("Paragraph 12.")).toBe(true);

      // The finished blocks keep their nodes as the text grows and when the
      // turn ends.
      const before = paragraphs(view.container);
      expect(before[0]).toBe(first);
      await view.update(snapshot(message(), false));
      await wait(50);
      const after = paragraphs(view.container);
      expect(after.length).toBe(before.length);
      after.forEach((node, index) => expect(node).toBe(before[index]));
      expect(shownText(view.container).includes("Paragraph 12.")).toBe(true);
    } finally {
      await unmountAll();
    }
  });

  test("an earlier read answering late does not replace a later one", async () => {
    try {
      let call = 0;
      answer = async () => {
        call += 1;
        if (call === 1) {
          await new Promise((resolve) => setTimeout(resolve, 500));
          return text(`${SUMMARY} early`);
        }
        return text(`${SUMMARY} late`);
      };
      const view = await mount(snapshot(message()));
      await wait(300);
      await view.update(snapshot(message()));
      await wait(100);
      expect(shownText(view.container)).toBe(`${SUMMARY} late`);
      await wait(400);
      expect(call).toBe(2);
      expect(shownText(view.container)).toBe(`${SUMMARY} late`);
    } finally {
      await unmountAll();
    }
  });

  test("a message whose detail cannot be read is marked incomplete", async () => {
    try {
      answer = () => Promise.reject(new Error("runtime gone"));
      const view = await mount(snapshot(message()));
      await wait(50);
      expect(shownText(view.container)).toBe(SUMMARY);
      const mark = view.container.querySelector(
        "[data-agent-message-incomplete]",
      );
      expect(mark?.textContent).toBe(
        m.sessions_chat_message_incomplete({
          reason: m.sessions_chat_detail_error({ message: "runtime gone" }),
        }),
      );
    } finally {
      await unmountAll();
    }
  });

  test("a message within its summary is shown without a read or a mark", async () => {
    try {
      answer = () => Promise.reject(new Error("must not read"));
      const view = await mount(snapshot(message(false)));
      await view.update(snapshot(message(false)));
      await wait(300);
      expect(reads).toEqual([]);
      expect(shownText(view.container)).toBe(SUMMARY);
      expect(
        view.container.querySelector("[data-agent-message-incomplete]"),
      ).toBeNull();
    } finally {
      await unmountAll();
    }
  });

  const messageCopy = (container: Element, role: "start" | "end" = "start") =>
    container.querySelector<HTMLButtonElement>(
      `[data-slot="message"][data-align="${role}"] [data-slot="message-footer"] [data-slot="message-copy-button"]`,
    );

  test("message actions copy the original text for each role and keep focus through clipboard failure and retry", async () => {
    const writes: string[] = [];
    let denied = true;
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        async writeText(value: string) {
          if (denied) throw new Error("denied");
          writes.push(value);
        },
      },
    });
    try {
      const markdown = "  [A](https://example.com)\n\n" + codeAnswer + "\n ";
      const userText = "  check @a.md\n    [B](https://example.com/b)  ";
      const prompt = snapshot({ ...message(false), summary: markdown }, false);
      const user = prompt.items[0];
      if (user.kind !== "user_message") throw new Error("expected user");
      user.summary = userText;
      user.segments = [
        { type: "text", text: "  check " },
        { type: "link", uri: "file:///private/a.md", name: "a.md" },
        { type: "text", text: userText.slice(userText.indexOf("\n")) },
      ];
      const { container } = await mount(prompt);
      const copyUser = messageCopy(container, "end")!;
      const copyAnswer = messageCopy(container)!;
      expect(
        container.querySelectorAll('[data-slot="message-footer"]').length,
      ).toBe(2);
      expect(container.querySelectorAll(copySelector).length).toBe(2);
      expect(copyUser.title).toBe(m.sessions_chat_copy_message());
      expect(copyUser.type).toBe("button");
      expect(copyAnswer.getAttribute("aria-label")).toBe(
        m.sessions_chat_copy_message(),
      );
      expect(writes).toEqual([]);
      copyUser.focus();
      await act(async () => copyUser.click());
      expect(copyUser.title).toBe(m.sessions_chat_copy_failed());
      expect(document.activeElement).toBe(copyUser);
      expect(writes).toEqual([]);
      denied = false;
      await act(async () => copyUser.click());
      expect(document.activeElement).toBe(copyUser);
      expect(copyUser.title).toBe(m.sessions_chat_copied());
      expect(copyAnswer.title).toBe(m.sessions_chat_copy_message());
      await act(async () => copyAnswer.click());
      expect(writes).toEqual([userText, markdown]);
      expect(reads).toEqual([]);
    } finally {
      await unmountAll();
    }
  });

  test("only the current session’s full user detail is copied beyond bounded segments", async () => {
    const writes: string[] = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        async writeText(value: string) {
          writes.push(value);
        },
      },
    });
    try {
      let resolve!: (value: AgentDetailOutcomeDto) => void;
      answer = () =>
        new Promise((done) => {
          resolve = done;
        });
      const prompt = snapshot(message(false));
      const user = prompt.items[0];
      if (user.kind !== "user_message") throw new Error("expected user");
      user.hasDetail = true;
      const view = await mount(prompt);
      const copy = () => messageCopy(view.container, "end");
      expect(copy()).toBeNull();
      const stale = resolve;
      const full = "  " + "x".repeat(9000) + "\n  end  ";
      const next = { ...prompt, session: { ...key, sessionId: "s2" } };
      await view.update(next);
      await wait(10);
      await act(async () => stale(text("wrong session")));
      expect(copy()).toBeNull();
      await act(async () => resolve(text(full)));
      await act(async () => copy()!.click());
      expect(writes).toEqual([full]);
      const spaces = " ".repeat(6000);
      const withFile = {
        ...user,
        segments: [
          { type: "link" as const, uri: "file:///private/n.md", name: "n.md" },
          { type: "text" as const, text: spaces.slice(0, 4000) },
        ],
      };
      await view.update({ ...next, items: [withFile] });
      expect(copy()).toBeNull();
      await wait(300);
      await act(async () => resolve(text("@n.md" + spaces + full)));
      await act(async () => copy()!.click());
      expect(writes).toEqual([full, "@n.md" + spaces + full]);
      expect(reads).toEqual(["user:t1", "user:t1", "user:t1"]);
    } finally {
      await unmountAll();
    }
  });

  test("attachments alone and empty messages have no footer", async () => {
    try {
      const prompt = snapshot({ ...message(false), summary: "" }, false);
      const user = prompt.items[0];
      if (user.kind !== "user_message") throw new Error("expected user");
      user.summary = "@n.md";
      user.segments = [
        { type: "link", uri: "file:///private/n.md", name: "n.md" },
      ];
      const view = await mount(prompt);
      expect(
        view.container.querySelector('[data-slot="message-footer"]'),
      ).toBeNull();
      await view.update({
        ...prompt,
        items: [
          { ...user, segments: [], summary: "[@n.md](file:///private/n.md)" },
        ],
      });
      expect(messageCopy(view.container, "end")).toBeNull();
    } finally {
      await unmountAll();
    }
  });

  const copySelector = '[data-slot="code-block-copy-button"]';
  const blockSelector = '[data-slot="code-block"]';
  const codeAnswer =
    "~~~js\n  const n = 1;\n\n  n++\n~~~\n\nAfter\n\n~~~custom-xyz\n  two\n~~~";

  test("changing locale updates code action labels in place and preserves each block's wrap state", async () => {
    try {
      const idle = snapshot({ ...message(false), summary: codeAnswer }, false);
      const view = await mount(idle);
      const blocks = view.container.querySelectorAll(blockSelector);
      expect(blocks).toHaveLength(2);
      const actions = Array.from(blocks, (block) => ({
        wrap: block.querySelector<HTMLButtonElement>("button[aria-pressed]")!,
        copy: block.querySelector<HTMLButtonElement>(copySelector)!,
      }));
      await act(async () => actions[0].wrap.click());

      for (const locale of ["en", "ru", "en"] as const) {
        await setLocale(locale, { reload: false });
        await view.update(idle);
        const wrapLabel = locale === "ru" ? "Переносить строки" : "Wrap lines";
        const copyLabel = locale === "ru" ? "Копировать код" : "Copy code";
        for (const [index, { wrap, copy }] of actions.entries()) {
          expect(wrap.isConnected && copy.isConnected).toBe(true);
          expect(wrap.getAttribute("aria-pressed")).toBe(String(index === 0));
          expect(wrap.title).toBe(wrapLabel);
          expect(wrap.getAttribute("aria-label")).toBe(wrapLabel);
          expect(copy.title).toBe(copyLabel);
          expect(copy.getAttribute("aria-label")).toBe(copyLabel);
        }
      }
    } finally {
      await setLocale("en", { reload: false });
      await unmountAll();
    }
  });

  test("code actions follow the whole answer across media and preserve independent wrap and exact copy after highlighting", async () => {
    const writes: string[] = [];
    let denied = true;
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        async writeText(value: string) {
          if (denied) throw new Error("denied");
          writes.push(value);
        },
      },
    });
    try {
      const item: AgentActivityItemDto = {
        ...message(false),
        kind: "agent_message",
        summary: codeAnswer,
        media: [
          {
            id: "p",
            offset: codeAnswer.indexOf("After"),
            kind: "file",
            name: "file",
            mimeType: null,
            size: null,
            hasData: false,
            path: null,
          },
        ],
      };
      const view = await mount(snapshot(item));
      const { container } = view;
      const blocks = container.querySelectorAll(blockSelector);
      expect(blocks.length).toBe(2);
      expect(container.querySelector(copySelector)).toBeNull();
      expect(
        container.querySelector('[data-streamdown="code-block"]'),
      ).toBeNull();
      const toggles = container.querySelectorAll<HTMLButtonElement>(
        "button[aria-pressed]",
      );
      expect(toggles.length).toBe(2);
      expect(toggles[0].title).toBe(m.markdown_reader_wrap_lines());
      await act(async () => toggles[0].click());
      const grown = { ...item, summary: codeAnswer + "\n\nMore" };
      await view.update(snapshot(grown));
      expect(container.querySelector(copySelector)).toBeNull();
      await view.update(snapshot(grown, false));
      for (
        let i = 0;
        i < 50 && !blocks[0].querySelector("code span[style]");
        i++
      )
        await wait(20);
      expect(blocks[0].querySelector("code span[style]")).not.toBeNull();
      expect(container.querySelector(blockSelector)).toBe(blocks[0]);
      expect(
        blocks[0].querySelectorAll('[data-slot="code-block-line"]').length,
      ).toBe(3);
      expect(blocks[0].querySelector("pre")?.hasAttribute("data-wrap")).toBe(
        true,
      );
      expect(toggles[0].getAttribute("aria-pressed")).toBe("true");
      expect(toggles[1].getAttribute("aria-pressed")).toBe("false");
      expect(blocks[1].querySelector("code")?.textContent).toBe("  two");
      const buttons =
        container.querySelectorAll<HTMLButtonElement>(copySelector);
      expect(buttons.length).toBe(2);
      await act(async () => buttons[0].click());
      expect(buttons[0].title).toBe(m.markdown_reader_copy_failed());
      expect(writes).toEqual([]);
      denied = false;
      await act(async () => buttons[0].click());
      expect(buttons[0].title).toBe(m.markdown_reader_copied());
      expect(buttons[1].title).toBe(m.markdown_reader_copy_code());
      await act(async () => toggles[0].click());
      await act(async () => buttons[0].click());
      await act(async () => buttons[1].click());
      const source = "  const n = 1;\n\n  n++";
      expect(writes).toEqual([source, source, "  two"]);
    } finally {
      await unmountAll();
    }
  });

  test("only the current full detail unlocks copy, never a summary, excerpt, outdated read or interrupted answer", async () => {
    const source = "~~~\nhello\n~~~";
    const item = () => ({ ...message(), summary: source });
    try {
      let resolve!: (value: AgentDetailOutcomeDto) => void;
      answer = () =>
        new Promise((done) => {
          resolve = done;
        });
      const view = await mount(snapshot(item()));
      const copy = () => view.container.querySelector(copySelector);
      expect(copy()).toBeNull();
      expect(messageCopy(view.container)).toBeNull();
      const stale = resolve;
      await view.update(snapshot(item(), false));
      await act(async () => stale(text(source)));
      expect(copy()).toBeNull();
      expect(messageCopy(view.container)).toBeNull();
      await wait(300);
      await act(async () => resolve(text(source)));
      expect(copy()).not.toBeNull();
      expect(messageCopy(view.container)).not.toBeNull();
      expect(
        view.container.querySelector('[data-slot="code-block-title"]'),
      ).toBeNull();
      await view.update(snapshot(item(), false));
      expect(copy()).toBeNull();
      expect(messageCopy(view.container)).toBeNull();
      await wait(300);
      await act(async () =>
        resolve({
          outcome: "available",
          blocks: [
            { type: "excerpt", head: source, omittedChars: 20, tail: "more" },
          ],
        }),
      );
      expect(view.container.querySelector(blockSelector)).not.toBeNull();
      expect(copy()).toBeNull();
      expect(messageCopy(view.container)).toBeNull();
      const short = { ...message(false), summary: source };
      const stopped = snapshot(short, false);
      const end = stopped.items.at(-1)!;
      if (end.kind === "turn_outcome") end.reason = "max_tokens";
      await view.update(stopped);
      expect(copy()).toBeNull();
      expect(messageCopy(view.container)).toBeNull();
      await view.update(snapshot(short, false));
      expect(copy()).not.toBeNull();
      expect(messageCopy(view.container)).not.toBeNull();
    } finally {
      await unmountAll();
    }
  });

  test("only explicit diagram activation opens an immutable image owned by this session", async () => {
    const opened: Parameters<OpenHeldMedia>[] = [];
    const summary = "~~~mermaid\nflowchart LR\n  Alpha --> Beta\n~~~\n";
    const value = snapshot({ ...message(false), summary });
    try {
      const { container, update } = await mount(value, undefined, (...args) => opened.push(args));
      const selector = "[data-markdown-reader-diagram]";
      for (let n = 0; n < 100 && !container.querySelector(selector); n++) await wait(20);
      const preview = container.querySelector<HTMLElement>(selector)!;
      expect(preview.tabIndex).toBe(0);
      const label = [...preview.querySelectorAll("text")].find((node) => node.textContent === "Alpha")!;
      const selection = window.getSelection()!;
      selection.selectAllChildren(label);
      expect(selection.toString()).toBe("Alpha");
      await act(async () => preview.click());
      selection.removeAllRanges();
      expect(opened).toHaveLength(0);
      label.textContent = "changed";
      await act(async () => preview.click());
      expect(document.activeElement).toBe(preview);
      await act(async () => {
        preview.dispatchEvent(new window.KeyboardEvent("keydown", { bubbles: true, key: "Enter" }));
      });
      const expand = container.querySelector<HTMLButtonElement>(`button[aria-label="${m.peek_expand()}"]`)!;
      await act(async () => expand.click());
      expect(document.activeElement).toBe(expand);
      await act(async () => container.querySelector<HTMLButtonElement>("button[aria-pressed]")!.click());
      expect(opened).toHaveLength(3);
      expect(new Set(opened.map(([media]) => media.key)).size).toBe(3);
      const [media, origin] = opened[2];
      expect(media.action).toBeUndefined();
      expect(origin?.fallback?.getAttribute("data-slot")).toBe("message-scroller-viewport");
      await update({ ...value, session: { ...key, sessionId: "other" } });
      expect(origin?.signal.aborted).toBe(true);
      const content = await media.load();
      if ("unavailable" in content) throw new Error("Missing image");
      try {
        const xml = await (await fetch(content.url)).text();
        const image = new DOMParser().parseFromString(xml, "image/svg+xml").documentElement;
        expect(image.localName).toBe("svg");
        expect(image.getAttribute("width")).toBe(String(content.snapshot?.width));
        expect(image.getAttribute("height")).toBe(String(content.snapshot?.height));
        expect(image.textContent).toContain("Alpha");
        expect(image.textContent).toContain("Beta");
        expect(image.textContent).not.toContain("changed");
        expect(image.querySelector("script,a,image,foreignObject,[href]")).toBeNull();
      } finally {
        content.release?.();
      }
    } finally {
      await unmountAll();
    }
  });

  test("two identical diagrams in a growing answer have independent mode, wrap and clipboard, including across media and reconnect", async () => {
    const writes: string[] = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        async writeText(value: string) {
          writes.push(value);
        },
      },
    });
    const source = "flowchart LR\r\n  Alpha --> Beta";
    const fence = "````mermaid\r\n" + source + "\r\n";
    const prefix = "Start\r\n\r\n" + fence + "````\r\n\r\nText\r\n\r\n" + fence;
    const item = (summary: string) => ({ ...message(false), summary });
    try {
      const view = await mount(snapshot(item(prefix)));
      const { container } = view;
      const blocks = container.querySelectorAll(blockSelector);
      expect(blocks).toHaveLength(2);
      expect(blocks[0].querySelector(copySelector)).toBeTruthy();
      expect(blocks[1].querySelector(copySelector)).toBeNull();
      const toggle = blocks[1].querySelector<HTMLButtonElement>(
        "button[aria-pressed]",
      )!;
      await act(async () => toggle.click());
      const wrap = blocks[1].querySelector<HTMLButtonElement>(
        `button[title="${m.markdown_reader_wrap_lines()}"]`,
      )!;
      await act(async () => wrap.click());
      expect(blocks[0].querySelector("pre")).toBeNull();
      expect(toggle.getAttribute("aria-label")).toBe("Show source");
      setLocale("ru", { reload: false });
      await view.update({ ...snapshot(item(prefix)), connection: "closed" });
      expect(toggle.getAttribute("aria-label")).toBe("Показать исходник");
      expect(blocks[1].querySelector(copySelector)).toBeNull();
      const provisional = prefix + "````";
      await view.update(snapshot(item(provisional)));
      expect(blocks[1].querySelector(copySelector)).toBeNull();
      const closed = provisional + "\r\n";
      const full = {
        ...message(false),
        kind: "agent_message" as const,
        summary: closed + "~~~js\nfoo\n~~~",
        media: [
          {
            id: "p",
            offset: closed.length,
            kind: "file" as const,
            name: "file",
            mimeType: null,
            size: null,
            hasData: false,
            path: null,
          },
        ],
      };
      await view.update(snapshot(full));
      expect(container.querySelectorAll(copySelector)).toHaveLength(2);
      expect(wrap.getAttribute("aria-pressed")).toBe("true");
      expect(toggle.isConnected).toBe(true);
      await act(async () =>
        blocks[1].querySelector<HTMLButtonElement>(copySelector)!.click(),
      );
      expect(writes).toEqual([source]);
      await view.update(snapshot(full, false));
      expect(container.querySelectorAll(copySelector)).toHaveLength(3);
      expect(wrap.isConnected).toBe(true);
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
    } finally {
      setLocale("en", { reload: false });
      await unmountAll();
    }
  });

  test("diagram resize follows the end or keeps the same line after returning from preview", async () => {
    // jsdom has no layout. Feed synthetic border boxes to the real timeline and scroller.
    const supports = CSS.supports;
    CSS.supports = () => false;
    const original = globalThis.ResizeObserver;
    const callbacks = new Map<Element, (height: number) => void>();
    globalThis.ResizeObserver = class {
      constructor(private callback: ResizeObserverCallback) {}
      observe(target: Element) {
        callbacks.set(target, (height) =>
          this.callback(
            [{
              target,
              borderBoxSize: [{ blockSize: height, inlineSize: 300 }],
              contentBoxSize: [],
              devicePixelContentBoxSize: [],
              contentRect: new DOMRect(0, 0, 300, height),
            }],
            this,
          ),
        );
      }
      unobserve(target: Element) {
        callbacks.delete(target);
      }
      disconnect() {}
    };
    try {
      let returnTo!: HTMLElement;
      const summary = "~~~mermaid\nflowchart LR\n Alpha --> Beta\n~~~\n\nTail";
      const view = await mount(
        snapshot({ ...message(false), summary }, false),
        undefined,
        () => {
          returnTo = document.activeElement as HTMLElement;
          returnTo.blur();
        },
      );
      const slot = (name: string) =>
        view.container.querySelector<HTMLElement>(`[data-slot="${name}"]`)!;
      const viewport = slot("message-scroller-viewport");
      const content = slot("message-scroller-content");
      const block = slot("code-block");
      let height = 200;
      Object.defineProperties(viewport, {
        clientHeight: { value: 400 },
        scrollHeight: { get: () => 1600 + height },
      });
      viewport.scrollTo = (options?: ScrollToOptions | number) => {
        if (typeof options === "object") viewport.scrollTop = options.top ?? 0;
      };
      block.getBoundingClientRect = () =>
        new DOMRect(0, 200 - viewport.scrollTop, 300, height);
      block.closest(
        '[data-slot="message-scroller-item"]',
      )!.getBoundingClientRect = () =>
        new DOMRect(0, -viewport.scrollTop, 300, viewport.scrollHeight);
      const resize = async (next: number) => {
        height = next;
        callbacks.get(block)!(height);
        callbacks.get(content)!(viewport.scrollHeight);
        await wait(35);
      };
      const gap = () =>
        viewport.scrollHeight - viewport.clientHeight - viewport.scrollTop;
      const line = () => 200 + height + 160 - viewport.scrollTop;
      await resize(200);
      expect(gap()).toBe(0);
      await resize(296);
      expect(gap()).toBe(0);
      const preview = () =>
        block.querySelector<HTMLElement>("[data-markdown-reader-diagram]");
      for (let n = 0; n < 100 && !preview(); n++) await wait(20);
      const wheel = new window.WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        deltaY: -300,
      });
      await act(async () => {
        preview()!.dispatchEvent(wheel);
        viewport.scrollTop = 600;
        viewport.dispatchEvent(new Event("scroll"));
      });
      expect(wheel.defaultPrevented).toBe(false);
      expect(line()).toBe(56);
      await act(async () => preview()!.click());
      expect(returnTo).toBe(preview()!);
      await resize(180);
      expect(line()).toBe(56);
      await act(async () =>
        returnTo.focus({ preventScroll: true }),
      );
      await resize(296);
      expect(line()).toBe(56);
      viewport.scrollTop = 150;
      await resize(380);
      expect(viewport.scrollTop).toBe(150);
    } finally {
      await unmountAll();
      CSS.supports = supports;
      globalThis.ResizeObserver = original;
    }
  });

  test("refreshing a streaming detail keeps the confirmed SVG mounted without granting stale actions", async () => {
    const source = "~~~mermaid\nflowchart LR\n Alpha --> Beta\n~~~\n\n";
    let tail = "Tail";
    answer = async () => text(source + tail);
    try {
      const view = await mount(snapshot(message()), undefined, () => {});
      const preview = () =>
        view.container.querySelector("[data-markdown-reader-diagram] svg");
      for (let n = 0; n < 100 && !preview(); n++) await wait(20);
      const svg = preview()!;
      expect(svg).toBeTruthy();
      const removed: Node[] = [];
      const observer = new MutationObserver((changes) => {
        for (const change of changes) removed.push(...change.removedNodes);
      });
      observer.observe(view.container, { childList: true, subtree: true });
      const expand = () =>
        view.container.querySelector(`button[aria-label="${m.peek_expand()}"]`);
      expect(expand()).toBeTruthy();
      let finish!: (value: AgentDetailOutcomeDto) => void;
      answer = () =>
        new Promise((resolve) => {
          finish = resolve;
        });
      for (const live of [true, false]) {
        await view.update(snapshot(message(), live));
        expect(preview()).toBe(svg);
        expect(expand()).toBeNull();
        expect(view.container.querySelector(copySelector)).toBeNull();
        await wait(275);
        tail += " more";
        await act(async () => finish(text(source + tail)));
        expect(view.container.textContent).toContain(tail);
        expect(preview()).toBe(svg);
        expect(expand()).toBeTruthy();
      }
      observer.disconnect();
      expect(removed.some((node) => node.contains(svg))).toBe(false);
    } finally {
      await unmountAll();
    }
  });

  test("visible Mermaid fences in a stale detail, summary or excerpt cannot unlock copy after a session change", async () => {
    const source = "~~~mermaid\nflowchart LR\n  Alpha --> Beta\n~~~\n";
    const item = () => ({ ...message(), summary: source });
    try {
      let resolve!: (value: AgentDetailOutcomeDto) => void;
      answer = () =>
        new Promise((done) => {
          resolve = done;
        });
      const view = await mount(snapshot(item()));
      const copy = () => view.container.querySelector(copySelector);
      expect(copy()).toBeNull();
      const stale = resolve;
      const next = () => ({
        ...snapshot(item()),
        session: { ...key, sessionId: "other" },
      });
      await view.update(next());
      await wait(10);
      await act(async () => stale(text(source)));
      expect(copy()).toBeNull();
      await act(async () =>
        resolve({
          outcome: "available",
          blocks: [
            { type: "excerpt", head: source, omittedChars: 20, tail: "more" },
          ],
        }),
      );
      expect(copy()).toBeNull();
      await view.update(next());
      await wait(300);
      await act(async () => resolve(text(source)));
      expect(copy()).toBeTruthy();
      await view.update(next());
      expect(copy()).toBeNull();
    } finally {
      await unmountAll();
    }
  });

  test("short delimiters inside long fences preserve literal markers and images in the clipboard", async () => {
    const writes: string[] = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        async writeText(value: string) {
          writes.push(value);
        },
      },
    });
    try {
      for (const mark of ["~", "`"]) {
        const source = [
          "graph LR",
          mark.repeat(3),
          "MEDIA:/a/one.png",
          "![one](/a/one.png)",
          "[[as_document]]",
        ].join("\n");
        const summary = mark.repeat(4) + "mermaid\n" + source + "\n";
        const item = (suffix: string) => ({
          ...message(false),
          summary: summary + suffix,
        });
        const view = await mount(snapshot(item("")));
        expect(view.container.querySelector(copySelector)).toBeNull();
        expect(view.container.querySelector("[data-media-state]")).toBeNull();
        await view.update(snapshot(item(mark.repeat(5) + "\n")));
        const copy =
          view.container.querySelector<HTMLButtonElement>(copySelector)!;
        await act(async () => copy.click());
        expect(writes.at(-1)).toBe(source);
        expect(view.container.querySelector("[data-media-state]")).toBeNull();
      }
    } finally {
      await unmountAll();
    }
  });

  async function wait(ms: number) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, ms));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
}

function installDomGlobals(dom: JSDOM) {
  Object.assign(dom.window.SVGElement.prototype, {
    getBBox: () => ({ x: 0, y: 0, width: 40, height: 16 }),
    getComputedTextLength: () => 40,
  });
  const values: Record<string, unknown> = {
    DOMParser: dom.window.DOMParser,
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
    customElements: dom.window.customElements,
    CSSStyleSheet: dom.window.CSSStyleSheet,
    DOMRect: dom.window.DOMRect,
    Document: dom.window.Document,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLInputElement: dom.window.HTMLInputElement,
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
