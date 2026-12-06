import * as bunTest from "bun:test";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { JSDOM } from "jsdom";

// Module mocks stay in this process, so the scenarios run in a child one.
if (process.env.SVODE_MANAGED_TERMINAL_DOM !== "1") {
  test("managed terminal surface DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_MANAGED_TERMINAL_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 60_000);
} else {
  const { mock } = bunTest;
  const dom = new JSDOM("<!doctype html><div id='app'></div>", {
    url: "http://localhost/",
    pretendToBeVisual: true,
  });
  // xterm reads the device pixel ratio through matchMedia when it opens.
  Object.defineProperty(dom.window, "matchMedia", {
    configurable: true,
    value: () => ({
      matches: false,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
    }),
  });
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    HTMLElement: dom.window.HTMLElement,
    Node: dom.window.Node,
    MutationObserver: dom.window.MutationObserver,
    KeyboardEvent: dom.window.KeyboardEvent,
    ResizeObserver: class {
      observe() {}
      disconnect() {}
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

  /** Everything the views wrote to PTY input, in order. */
  const ptyInput: Array<{ ptyId: string; data: string }> = [];
  const noListener = async () => () => {};
  type AttachmentMessage = import("../api/terminal").TerminalAttachmentMessage;
  const attachments = new Map<string, (message: AttachmentMessage) => void>();
  const ptyResize: string[] = [];
  const initialTail = new Map<string, string>();
  const killed: string[] = [];

  mock.module("@/features/terminal/api/terminal", () => ({
    captureTerminalInput: () => () => true,
    openTerminalAttachment: async (
      ptyId: string,
      _after: number,
      deliver: (message: AttachmentMessage) => void,
    ) => {
      attachments.set(ptyId, deliver);
      deliver({
        kind: "snapshot",
        position: 1,
        value: {
          attachmentId: "attachment",
          writer: { name: "This device", grant: "original" },
          chunks: [{ position: 1, data: initialTail.get(ptyId) ?? "\x1b[c" }],
          gap: false,
          live: true,
        },
      });
    },
    takeoverTerminal: async (ptyId: string) => {
      attachments.get(ptyId)?.({
        kind: "delta",
        position: 4,
        value: {
          type: "writer",
          writer: { name: "This device", grant: "new" },
        },
      });
    },
    detachPanelRoute: (ptyId: string) => {
      attachments.delete(ptyId);
    },
    isHostedPrivateSignInTerminal: (ptyId: string) =>
      ptyId.startsWith("hosted-sign-in"),
    spawnTerminal: async () => ({ ptyId: "spawned", cwd: "/" }),
    spawnManagedTerminal: async () => ({ ptyId: "spawned", cwd: "/" }),
    writeTerminal: async (ptyId: string, data: string) => {
      ptyInput.push({ ptyId, data });
    },
    resizeTerminal: async (ptyId: string) => {
      ptyResize.push(ptyId);
    },
    killTerminal: async (ptyId: string) => {
      killed.push(ptyId);
    },
    listTerminals: async () => [],
    prepareTerminalPaths: async () => "",
    prepareTerminalResourcePaths: async () => "",
    registerAgentTerminalSession: async () => {},
    onTerminalOutput: noListener,
    onTerminalExit: noListener,
    onTerminalError: noListener,
  }));

  const { ManagedTerminalSurface } = await import("./managed-terminal-surface");
  const {
    PrivateSignInTerminalSurface,
    subscribePrivateSignInTerminalExit,
    closePrivateSignInTerminalSurface,
  } = await import("./private-sign-in-terminal-surface");
  const { TerminalPane } = await import("./terminal-pane");
  const { restorePanelOutput, stopPanelOutput } =
    await import("../lib/panel-output");
  const { clearTerminalOutput } =
    await import("@/features/terminal/lib/output-bus");
  // Observe the real xterm parser's completion callback, not a fixed sleep.
  const { Terminal } = await import("@xterm/xterm");
  let parsing = 0;
  const originalWrite = Terminal.prototype.write;
  Terminal.prototype.write = function (data, callback) {
    parsing += 1;
    return originalWrite.call(this, data, () => {
      parsing -= 1;
      callback?.();
    });
  };

  const TERMINAL_REQUESTS = "\x1b[c\x1b[6n\x1b]11;?\x07";
  const DA1_ANSWER = "\x1b[?1;2c";

  const inputOf = (ptyId: string) =>
    ptyInput.filter((entry) => entry.ptyId === ptyId).map(({ data }) => data);

  /** Wait for actual replay/live parse completion, even under CPU load. */
  async function settle() {
    const deadline = Date.now() + 5_000;
    while (parsing) {
      if (Date.now() >= deadline)
        throw new Error("xterm did not parse queued writes");
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
  }

  async function mountView(ptyId: string) {
    const host = dom.window.document.createElement("div");
    dom.window.document.getElementById("app")!.append(host);
    const root = createRoot(host);
    await act(async () => {
      root.render(
        <ManagedTerminalSurface
          projectPath="/fixture"
          ptyId={ptyId}
          autoFocus={false}
        />,
      );
    });
    await settle();
    return { host, root };
  }

  async function unmountView({
    host,
    root,
  }: {
    host: HTMLElement;
    root: Root;
  }) {
    await act(async () => root.unmount());
    host.remove();
  }

  /** Types one printable character into the view, as a keyboard does. */
  async function typeInto(host: HTMLElement, char: string) {
    const textarea = host.querySelector<HTMLTextAreaElement>(
      ".xterm-helper-textarea",
    )!;
    await act(async () => {
      textarea.dispatchEvent(
        new dom.window.KeyboardEvent("keydown", {
          key: char,
          keyCode: char.toUpperCase().charCodeAt(0),
          bubbles: true,
        }),
      );
    });
  }

  test("showing a terminal again does not answer replayed requests", async () => {
    const ptyId = "replayed-requests";
    initialTail.set(ptyId, "agent prompt " + TERMINAL_REQUESTS);

    const view = await mountView(ptyId);
    // The parser callback can precede the DOM renderer's animation frame.
    // Wait for painted prompt evidence, not a guessed number of milliseconds.
    const deadline = Date.now() + 5_000;
    while (!view.host.textContent?.includes("agent prompt")) {
      if (Date.now() >= deadline)
        throw new Error("xterm did not render the replayed prompt");
      await act(async () => {
        await new Promise<void>((resolve) =>
          requestAnimationFrame(() => resolve()),
        );
      });
    }
    expect(view.host.textContent?.includes("agent prompt")).toBe(true);
    expect(inputOf(ptyId)).toEqual([]);

    // A request the program sends while the terminal is shown is answered.
    await act(async () =>
      attachments.get(ptyId)!({
        kind: "delta",
        position: 2,
        value: { type: "output", data: "\x1b[c" },
      }),
    );
    await settle();
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER]);

    await typeInto(view.host, "x");
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER, "x"]);

    await unmountView(view);
    clearTerminalOutput(ptyId);
  });

  test("only the last shown view of a PTY writes its input", async () => {
    const ptyId = "two-views";
    initialTail.set(ptyId, TERMINAL_REQUESTS);

    const leaving = await mountView(ptyId);
    const arriving = await mountView(ptyId);
    expect(inputOf(ptyId)).toEqual([]);

    await act(async () =>
      attachments.get(ptyId)!({
        kind: "delta",
        position: 2,
        value: { type: "output", data: "\x1b[c" },
      }),
    );
    await settle();
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER]);

    await typeInto(leaving.host, "a");
    await typeInto(arriving.host, "b");
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER, "b"]);

    await unmountView(arriving);
    expect(attachments.has(ptyId)).toBe(true);
    await typeInto(leaving.host, "c");
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER, "b", "c"]);

    await unmountView(leaving);
    expect(attachments.has(ptyId)).toBe(false);
    expect(killed).not.toContain(ptyId);
    clearTerminalOutput(ptyId);
  });

  test("panel reconnect and takeover suppress queued read-only and replay replies", async () => {
    const ptyId = "restored-panel";
    await restorePanelOutput(ptyId, () => {});
    const host = dom.window.document.createElement("div");
    dom.window.document.getElementById("app")!.append(host);
    const root = createRoot(host);
    const tab = {
      id: ptyId,
      ptyId,
      title: "Shell",
      cwd: "/fixture",
      scope: "project" as const,
      scopeId: "fixture",
      status: "ready" as const,
      error: null,
      createdAt: "2026-12-03",
    };
    await act(async () =>
      root.render(<TerminalPane tab={tab} active panelOpen />),
    );
    await settle();
    expect(inputOf(ptyId)).toEqual([]);
    const emit = attachments.get(ptyId)!;
    await act(async () => emit({ kind: "reconnecting" }));
    expect(host.querySelector('[role="status"]')?.textContent).toContain(
      "Connecting",
    );
    await typeInto(host, "x");
    const resizedBefore = ptyResize.filter((id) => id === ptyId).length;
    await act(async () =>
      emit({
        kind: "snapshot",
        position: 2,
        value: {
          attachmentId: "new-attachment",
          writer: { name: "Other laptop", grant: null },
          chunks: [{ position: 2, data: TERMINAL_REQUESTS }],
          gap: true,
          live: true,
        },
      }),
    );
    await settle();
    expect(host.querySelector('[role="status"]')?.textContent).toContain(
      "Other laptop",
    );
    expect(host.querySelector('[role="status"]')?.textContent).toContain(
      "partially restored",
    );
    await typeInto(host, "y");
    expect(inputOf(ptyId)).toEqual([]);
    expect(ptyResize.filter((id) => id === ptyId)).toHaveLength(resizedBefore);

    // A request received while read-only but not parsed yet must not answer
    // just because takeover succeeds before the renderer drains its queue.
    await act(async () => {
      emit({
        kind: "delta",
        position: 3,
        value: { type: "output", data: TERMINAL_REQUESTS },
      });
      host.querySelector("button")!.click();
    });
    await settle();
    expect(inputOf(ptyId)).toEqual([]);
    expect(ptyResize.filter((id) => id === ptyId).length).toBeGreaterThan(
      resizedBefore,
    );
    await act(async () =>
      emit({
        kind: "delta",
        position: 5,
        value: { type: "output", data: "\x1b[c" },
      }),
    );
    await settle();
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER]);
    await typeInto(host, "z");
    expect(inputOf(ptyId)).toEqual([DA1_ANSWER, "z"]);
    await unmountView({ host, root });
    stopPanelOutput(ptyId);
  });
  test("managed session uses the same remote writer/gap and detaches on unmount", async () => {
    const ptyId = "managed-remote";
    const view = await mountView(ptyId);
    const emit = attachments.get(ptyId)!;
    await act(async () => emit({ kind: "reconnecting" }));
    await typeInto(view.host, "a");
    expect(inputOf(ptyId)).toEqual([]);
    await act(async () =>
      emit({
        kind: "snapshot",
        position: 2,
        value: {
          attachmentId: "remote",
          writer: { name: "Other device", grant: null },
          chunks: [{ position: 2, data: TERMINAL_REQUESTS }],
          gap: true,
          live: true,
          channelBacked: true,
        },
      }),
    );
    await settle();
    expect(view.host.querySelector('[role="status"]')?.textContent).toContain(
      "Other device",
    );
    await act(async () => view.host.querySelector("button")!.click());
    await settle();
    expect(inputOf(ptyId)).toEqual([]);
    await typeInto(view.host, "b");
    expect(inputOf(ptyId)).toEqual(["b"]);
    await unmountView(view);
    expect(attachments.has(ptyId)).toBe(false);
    expect(killed).not.toContain(ptyId);
  });
  test("host private sign-in uses positioned replay and private writer, never ordinary takeover", async () => {
    const ptyId = "hosted-sign-in-fixture";
    const host = document.createElement("div");
    document.body.append(host);
    const root = createRoot(host);
    const exits: string[] = [];
    const stop = subscribePrivateSignInTerminalExit((id) => exits.push(id));
    await act(async () =>
      root.render(<PrivateSignInTerminalSurface ptyId={ptyId} />),
    );
    await settle();
    expect(inputOf(ptyId)).toEqual([]); // no replay-generated reply
    const emit = attachments.get(ptyId)!;
    await act(async () =>
      emit({
        kind: "snapshot",
        position: 2,
        value: {
          attachmentId: "private",
          writer: { name: "This device", grant: null },
          chunks: [{ position: 2, data: TERMINAL_REQUESTS }],
          live: true,
          gap: true,
          channelBacked: true,
        },
      }),
    );
    await settle();
    expect(host.querySelector('[role="status"]')?.textContent).toContain(
      "This device",
    );
    expect(host.querySelector("button")).toBeNull(); // no takeover control
    await typeInto(host, "x");
    expect(inputOf(ptyId)).toEqual([]);
    await act(async () =>
      emit({
        kind: "delta",
        position: 3,
        value: {
          type: "writer",
          writer: { name: "This device", grant: "new" },
        },
      }),
    );
    await settle();
    await typeInto(host, "y");
    expect(inputOf(ptyId)).toEqual(["y"]);
    const other = await mountView("ordinary-during-sign-in-retry");
    await act(async () =>
      attachments.get("ordinary-during-sign-in-retry")!({
        kind: "snapshot",
        position: 2,
        value: {
          attachmentId: "ordinary",
          writer: { name: "local", grant: "ordinary" },
          chunks: [],
          live: true,
          gap: false,
          channelBacked: true,
        },
      }),
    );
    await act(async () => emit({ kind: "unavailable" }));
    await act(async () => host.querySelector("button")!.click());
    await settle();
    expect(attachments.has("ordinary-during-sign-in-retry")).toBe(true);
    await act(async () =>
      attachments.get(ptyId)!({
        kind: "snapshot",
        position: 3,
        value: {
          attachmentId: "private",
          writer: { name: "local", grant: "private" },
          chunks: [],
          live: true,
          gap: false,
          channelBacked: true,
        },
      }),
    );
    await act(async () =>
      attachments.get("ordinary-during-sign-in-retry")!({
        kind: "unavailable",
      }),
    );
    await act(async () => other.host.querySelector("button")!.click());
    await settle();
    expect(attachments.has(ptyId)).toBe(true);
    await unmountView(other);
    await act(async () =>
      attachments.get(ptyId)!({
        kind: "delta",
        position: 4,
        value: { type: "exit" },
      }),
    );
    expect(exits).toEqual([ptyId]);
    await act(async () =>
      emit({
        kind: "snapshot",
        position: 5,
        value: {
          attachmentId: "settled",
          writer: null,
          chunks: [],
          live: false,
          gap: false,
          error: "fixture failure",
        },
      }),
    );
    expect(host.querySelector('[role="status"]')?.textContent).toContain(
      "fixture failure",
    );
    await closePrivateSignInTerminalSurface(ptyId);
    expect(killed).toContain(ptyId);
    stop();
    await unmountView({ host, root });
    expect(attachments.has(ptyId)).toBe(false);
  });
}
