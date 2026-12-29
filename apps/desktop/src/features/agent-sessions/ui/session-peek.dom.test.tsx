import { expect, test } from "bun:test";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { JSDOM } from "jsdom";
import type { AgentSession as ListedAgentSession } from "../api";
import type { AgentSessionTarget } from "../model";

if (process.env.SVODE_AGENT_SESSION_PEEK_DOM !== "1") {
  test("session peek DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_AGENT_SESSION_PEEK_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const { mock } = bunTest;
  const dom = new JSDOM(
    "<!doctype html><html><body><div id='app'></div></body></html>",
    { url: "http://localhost/", pretendToBeVisual: true },
  );
  installDomGlobals(dom);

  const closedPtys: string[] = [];
  /** Why the next terminal closing fails, if it does. */
  let closeTerminalFailure: Error | null = null;
  /** Toasts shown, by message. */
  const toasts: string[] = [];
  const realSonner = await import("sonner");
  const recordToast = (message: unknown) => {
    toasts.push(String(message));
  };
  mock.module("sonner", () => ({
    ...realSonner,
    toast: Object.assign(recordToast, {
      error: recordToast,
      info: recordToast,
      success: recordToast,
      warning: recordToast,
      dismiss: () => {},
    }),
  }));
  /** PTYs that are tabs of the terminal panel, and the ones asked to show. */
  const panelPtys = new Set<string>();
  const shownPanelPtys: string[] = [];
  let exitListener: ((ptyId: string) => void) | null = null;
  mock.module("@/features/terminal/session-surface", () => ({
    PrivateSignInTerminalSurface: () => null,
    closePrivateSignInTerminalSurface: async () => undefined,
    subscribePrivateSignInTerminalExit: () => () => undefined,
    ManagedTerminalSurface: ({
      ptyId,
      autoFocus,
    }: {
      ptyId: string;
      autoFocus?: boolean;
    }) => (
      <div
        tabIndex={0}
        data-terminal={ptyId}
        data-autofocus={String(Boolean(autoFocus))}
      />
    ),
    closeManagedTerminalSurface: async (ptyId: string) => {
      closedPtys.push(ptyId);
      if (closeTerminalFailure) throw closeTerminalFailure;
      // The killed terminal no longer runs the session in the next list.
      listed = listed.map((item) =>
        item.runtime?.ptyId === ptyId ? { ...item, runtime: undefined } : item,
      );
    },
    spawnManagedTerminalSurface: async () => ({
      ptyId: "pty-new",
      cwd: "/project",
    }),
    usePanelTerminal: (ptyId: string | null) => ({
      inPanel: ptyId !== null && panelPtys.has(ptyId),
      show: () => {
        if (ptyId) shownPanelPtys.push(ptyId);
      },
    }),
    subscribeAddressedTerminalExit: (listener: (ptyId: string) => void) => {
      exitListener = listener;
      return () => {
        if (exitListener === listener) exitListener = null;
      };
    },
    registerAgentTerminalSession: async () => undefined,
  }));
  const realExternalOpen = await import("@/features/external-open");
  mock.module("@/features/external-open", () => ({
    ...realExternalOpen,
    ExternalAppIcon: () => null,
  }));
  const spaceState = {
    activeRootName: "Project",
    activeRootPath: "/project",
    rootSpaces: [],
    spaces: [] as { id: string; path: string; name: string; status: string }[],
  };
  mock.module("@/features/space", () => ({
    getRootOpeningEpoch: () => 0,
    getSpaceSnapshot: () => spaceState,
    hasPendingRootEntry: () => false,
    useSpace: (selector?: (state: typeof spaceState) => unknown) =>
      selector ? selector(spaceState) : spaceState,
  }));

  let listed: ListedAgentSession[] = [];
  /** Holds the session lists back, as while a session is being checked. */
  let listGate: Promise<void> | null = null;
  let readCatalog: (() => unknown) | null = null;
  const commands: string[] = [];
  /** The intent of each opening in the chat, and what the next one answers. */
  const openings: string[] = [];
  let openingOutcome: (intent: string) => unknown = () => ({
    outcome: "unsupported",
  });
  let delegated:
    | ((args: Record<string, unknown>, publish: (snapshot: unknown) => void) => void)
    | undefined;
  const cancellations: Record<string, unknown>[] = [];
  const detailReads: Record<string, unknown>[] = [];
  /** Writer and turn of the snapshot a chat subscription delivers. */
  let snapshotWriter: "none" | "acp" = "none";
  let snapshotTurn: "none" | "running" = "none";
  /** The message a reading of the history replays. */
  let replayedMessage = "Earlier";
  /** Prompts the runtime accepted, and files that are no longer there. */
  const prompts: unknown[] = [];
  const missingPaths = new Set<string>();
  /** Attachments the shell was asked to open. */
  const openedAttachments: string[] = [];
  /** The Routine runs the Routines owner resolves sessions to. */
  let routineLinks: {
    launchId: string;
    agentSessionId: string;
    launch: Record<string, unknown>;
  }[] = [];
  let routineRefresh: ((payload: Record<string, unknown>) => unknown) | null = null;
  let routineOwner = { machineId: "test-machine", participantId: "test-owner" };
  /** The installed external applications, and what they were asked to open. */
  const externalApps = [
    {
      id: "file_manager",
      label: "Finder",
      kind: "file_manager",
      isDefault: true,
      icon: null,
    },
    {
      id: "terminal",
      label: "Terminal",
      kind: "terminal",
      isDefault: false,
      icon: null,
    },
    {
      id: "iterm2",
      label: "iTerm2",
      kind: "terminal",
      isDefault: false,
      icon: null,
    },
  ];
  const openedApps: unknown[] = [];
  const { mockNativeIpc } = await import("@/platform/native/testing");
  mockNativeIpc((command, args) => {
    const payload = (args ?? {}) as Record<string, unknown>;
    commands.push(command);
    if (
      command === "agent_sessions_list" ||
      command === "agent_sessions_refresh"
    ) {
      if (payload.routineTarget) {
        expect(routineRefresh).not.toBeNull();
        return routineRefresh?.(payload);
      }
      const result = readCatalog ?? (() => ({
        ...listResult(listed),
        ...(routineRefresh && { owner: routineOwner }),
      }));
      return listGate ? listGate.then(result) : result();
    }
    if (command === "agent_sessions_hot_status") {
      return {
        generatedAt: "2026-09-29T10:00:00Z",
        projectPath: payload.projectPath,
        sessions: [],
        checkedSessions: 0,
        updatedSessions: 0,
        skippedSessions: 0,
        sources: [],
      };
    }
    if (command === "agent_sessions_reenter") {
      return {
        mode: "spawned-resume-pty",
        sessionId: payload.sessionId,
        ptyId: `pty-resume-${String(payload.sessionId)}`,
        cwd: "/project",
      };
    }
    if (command === "agent_runtime_open_session") {
      openings.push(payload.intent as string);
      return openingOutcome(payload.intent as string);
    }
    if (delegated && command === "agent_runtime_queue_snapshot") {
      if (payload.channel) return 20;
      return {
        revision: 1,
        paused: null,
        sendingOperation: null,
        rows: [
          {
            id: "queued",
            version: 1,
            message: { parts: [{ type: "text", text: "Next prompt" }] },
            editing: false,
            sending: false,
            uncertain: false,
          },
        ],
      };
    }
    if (command === "agent_runtime_child_detail") {
      detailReads.push(payload);
      return {
        outcome: "available",
        blocks: [{ type: "text", text: "Child only details" }],
      };
    }
    if (command === "agent_runtime_child_cancel") {
      cancellations.push(payload);
      return false;
    }
    if (command === "agent_runtime_subscribe") {
      const channel = payload.channel as { id: number };
      const internals = (
        window as unknown as {
          __TAURI_INTERNALS__: {
            runCallback: (id: number, data: unknown) => void;
          };
        }
      ).__TAURI_INTERNALS__;
      if (delegated) {
        let index = 0;
        delegated(payload, (value) =>
          internals.runCallback(channel.id, {
            index: index++,
            message: { type: "snapshot", value },
          }),
        );
        return channel.id;
      }
      setTimeout(() =>
        internals.runCallback(channel.id, {
          index: 0,
          message: {
            type: "snapshot",
            value: readSnapshot(payload.session, snapshotWriter, snapshotTurn),
          },
        }),
      );
      return 1;
    }
    if (command === "agent_runtime_unsubscribe") return null;
    if (command === "agent_runtime_release_session") return null;
    if (command === "agent_runtime_prompt") {
      prompts.push(payload.prompt);
      return "turn-1";
    }
    if (command === "path_exists")
      return !missingPaths.has(String(payload.path));
    if (command === "list_project_openers") return externalApps;
    if (command === "open_project_in_tool") {
      openedApps.push(payload);
      return null;
    }
    if (command === "agent_setup_chat_agents")
      return { agents: [], last: null };
    if (command === "routines_resolve_launches") {
      const launchIds = payload.launchIds as string[];
      const sessionIds = payload.sessionIds as string[];
      return routineLinks.filter(
        (link) =>
          launchIds.includes(link.launchId) ||
          sessionIds.includes(link.agentSessionId),
      );
    }
    if (command.startsWith("plugin:event|")) return 1;
    throw new Error(`unexpected command ${command}`);
  });

  const m = await import("@/paraglide/messages.js");
  const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
  const { sessionDraftKey, writeComposerDraft } =
    await import("../chat/model/composer");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { AttachmentOpenerContext } =
    await import("../chat/hooks/use-attachment-opener");
  const {
    subscribeAgentSessionTerminalFollow,
    useAgentSessionCatalog,
    useAgentSessionCatalogLifecycle,
  } = await import("../hooks");
  let reloadCatalog: () => Promise<void> = async () => {};
  const { AgentSessionPeek } = await import("./session-peek");
  const { AgentSessionMainSurface } = await import("./session-main-surface");
  const { ProjectExternalOpenButton } =
    await import("@/features/external-open");

  function Harness({
    projectPath,
    target,
    focusTerminal,
    onOpenChange,
    main = false,
  }: {
    projectPath: string;
    target: AgentSessionTarget | null;
    focusTerminal?: boolean;
    onOpenChange: (open: boolean) => void;
    /** The session in the main area, its top bar part in `[data-main-header]`. */
    main?: boolean;
  }) {
    useAgentSessionCatalogLifecycle(projectPath);
    const load = useAgentSessionCatalog((state) => state.load);
    useEffect(() => {
      reloadCatalog = load;
    }, [load]);
    return (
      <TooltipProvider>
        <AttachmentOpenerContext.Provider
          value={(attachment) => openedAttachments.push(attachment.path)}
        >
          {main && target ? (
            <AgentSessionMainSurface
              target={target}
              focus={false}
              onOpenRoutine={() => undefined}
              renderHeader={({ spacePath, current, menu, openWith }) => (
                <div data-main-header data-space={spacePath}>
                  {current}
                  {menu}
                  <ProjectExternalOpenButton
                    projectPath={projectPath}
                    objectGroup={openWith ?? undefined}
                  />
                </div>
              )}
            />
          ) : (
            <AgentSessionPeek
              target={target}
              focusTerminal={focusTerminal}
              onOpenChange={onOpenChange}
              onExpand={async () => true}
              onOpenRoutine={() => undefined}
            />
          )}
        </AttachmentOpenerContext.Provider>
      </TooltipProvider>
    );
  }

  const mounted: Root[] = [];
  /** A test whose mounted peeks and portals are removed even when it fails. */
  function peekTest(name: string, fn: () => Promise<void>) {
    test(name, async () => {
      try {
        await fn();
      } finally {
        for (const root of mounted.splice(0)) {
          await act(async () => root.unmount());
        }
        delegated = undefined;
        cancellations.length = 0;
        detailReads.length = 0;
        document.body.innerHTML = "";
        window.localStorage.clear();
      }
    });
  }

  async function mountPeek(
    projectPath: string,
    target: AgentSessionTarget,
    focusTerminal?: boolean,
    main = false,
  ) {
    const container = document.createElement("div");
    document.body.append(container);
    const root: Root = createRoot(container);
    mounted.push(root);
    const openChanges: boolean[] = [];
    const render = async (next: AgentSessionTarget | null) => {
      await act(async () => {
        root.render(
          <Harness
            projectPath={projectPath}
            target={next}
            focusTerminal={focusTerminal}
            onOpenChange={(open) => openChanges.push(open)}
            main={main}
          />,
        );
      });
      await settle();
    };
    await render(target);
    return { openChanges };
  }

  function childRow(name: string, parent = "root") {
    return {
      id: "work:" + name,
      child: name,
      parent,
      group: parent,
      number: 1,
      parentTurn: parent === "root" ? "replay:1" : "work:" + parent,
      afterItem: "u1",
      title: name,
      description: "Inspect " + name,
      state: "running",
      current: true,
      canCancel: false,
      waiting: false,
      cancellation: null,
      startedMs: Date.now() - 4000,
      endedMs: null,
      actions: 3,
      lastAction: "Read " + name,
      preview: null,
    };
  }
  async function delegatedChat(
    main: boolean,
    rows: unknown[],
    child?: (id: string, show: (value: unknown) => void) => void,
    items?: unknown[],
  ) {
    const key = { agent: "codex", namespace: "native", sessionId: "root" };
    const id = main ? "codex:main-delegates" : "codex:peek-delegates";
    listed = [
      session({
        id,
        title: "Root",
        capabilities: { canResume: true, canOpenInChat: true },
      }),
    ];
    openingOutcome = () => ({
      outcome: "opened",
      session: key,
      liveness: "free",
    });
    const snapshot = {
      ...readSnapshot(key, "acp", "none"),
      ...(items && { items }),
    };
    let send!: (value: unknown) => void;
    delegated = (args, publish) => {
      expect(args.delegation).toBe(true);
      if (args.assignment) return child?.(String(args.assignment), publish);
      send = publish;
      publish({ ...snapshot, assignments: rows });
    };
    writeComposerDraft(sessionDraftKey(id), {
      parts: [{ type: "text", text: "Retained draft" }],
    });
    await mountPeek("/project", { sessionId: id, launchId: null }, false, main);
    return async (assignments: unknown[], pending: unknown = null) => {
      await act(async () => send({ ...snapshot, assignments, pending }));
      await settle();
    };
  }

  peekTest(
    "delegation in the main chat isolates delayed reads, retries only the feed and resolves the right permission tool",
    async () => {
      const a = childRow("Delayed");
      const b = { ...childRow("Retry"), waiting: true };
      const key = { agent: "codex", namespace: "native", sessionId: "root" };
      const snap = readSnapshot(key, "none", "none");
      const tool = {
        ...snap.items[0],
        id: "t",
        kind: "tool_call",
        tool: "execute",
        summary: "Parent tool",
        media: [],
        locations: [],
        mcpCalls: [],
      };
      const rows = [a, b, childRow("Other")];
      let late!: (snapshot: unknown) => void;
      let attempts = 0;
      const show = await delegatedChat(
        true,
        rows,
        (id, publish) => {
          if (id === a.id) {
            late = publish;
            return;
          }
          if (++attempts === 1) throw new Error("offline");
          publish({
            ...snap,
            items: [
              { ...tool, turnId: id, summary: "Child tool", hasDetail: true },
              {
                ...snap.items[0],
                turnId: id,
                kind: "reasoning",
                summary: "Private reasoning",
              },
              {
                ...snap.items[0],
                id: "p",
                turnId: id,
                kind: "plan",
                entries: [{ content: "Child plan", status: "completed" }],
              },
              {
                ...snap.items[0],
                id: "answer",
                turnId: id,
                kind: "agent_message",
                summary: "Child result",
                media: [],
              },
            ],
          });
        },
        [snap.items[0], tool],
      );
      expect(
        document.querySelectorAll("[data-child-badges] button"),
      ).toHaveLength(3);
      const retry = buttonByLabel(
        "Retry · " + m.sessions_status_requires_action(),
      );
      expect(document.querySelector("[data-child-badges] button")).toBe(retry);
      await click(buttonByLabel("Delayed · " + m.sessions_status_running()));
      expect(
        document.querySelector("[role=dialog] [aria-busy=true]"),
      ).not.toBeNull();
      await click(buttonByLabel(m.peek_close()));
      await click(retry);
      await click(buttonByText(m.sessions_chat_agent_retry()));
      expect(attempts).toBe(2);
      await act(async () =>
        late({
          ...snap,
          items: [{ ...snap.items[0], summary: "Old assignment" }],
        }),
      );
      await settle();
      const dialog = document.querySelector<HTMLElement>("[role=dialog]")!;
      expect(dialog.textContent).not.toContain("Old assignment");
      expect(dialog.textContent).toContain("Child result");
      expect(dialog.textContent).toContain("Child plan");
      await pressEscape(dialog.querySelector("button")!);
      expect(document.body.textContent).not.toContain("Private reasoning");
      await show(rows, {
        id: "req",
        kind: "permission",
        toolCallId: "t",
        title: "Confirm",
        options: [{ label: "No", id: "deny", kind: "reject_once" }],
        fields: [],
        state: "pending",
        child: "Retry",
      });
      const card = document.querySelector(
        '[role=region][aria-label="' +
          m.sessions_chat_request_permission() +
          '"]',
      )!;
      expect(card.textContent).toContain("Child tool");
      expect(card.textContent).not.toContain("Parent tool");
      expect(detailReads.at(-1)?.assignment).toBe(b.id);
      expect(card.textContent).toContain("Child only details");
    },
  );

  peekTest(
    "delegation opens an earlier assignment with the same child's full retained history",
    async () => {
      const current = childRow("Scout");
      const previous = {
        ...current,
        id: "old",
        group: "first",
        description: "Earlier task",
        current: false,
        state: { idle: "end_turn" },
        endedMs: Date.now(),
      };
      let selected = "";
      await delegatedChat(true, [previous, current], (id, publish) => {
        selected = id;
        const snapshot = readSnapshot(
          { agent: "codex", namespace: "native", sessionId: "root" },
          "none",
          "none",
        );
        publish({
          ...snapshot,
          items: [
            {
              ...snapshot.items[0],
              turnId: previous.id,
              summary: "Earlier result",
            },
            {
              ...snapshot.items[0],
              id: "u2",
              turnId: current.id,
              summary: "Later result",
            },
          ],
        });
      });
      await click(
        document.querySelector(
          '[data-slot="collapsible-trigger"][aria-expanded="false"]',
        )!,
      );
      await click(
        Array.from(document.querySelectorAll("button")).find((el) =>
          el.textContent?.includes("Earlier task"),
        ),
      );
      expect(selected).toBe(previous.id);
      const dialog = document.querySelector("[role=dialog]")!;
      expect(dialog.textContent).toContain("Earlier result");
      expect(dialog.textContent).toContain("Later result");
      expect(buttonByText(m.sessions_child_stop())).toBeUndefined();
    },
  );

  peekTest(
    "delegation folds only on success, respects manual expansion and keeps errors visible",
    async () => {
      const row = childRow("Scout");
      const show = await delegatedChat(true, [row]);
      const toggle = () =>
        document.querySelector<HTMLButtonElement>(
          '[data-slot="collapsible-trigger"]',
        )!;
      expect(toggle().getAttribute("aria-expanded")).toBe("true");
      expect(document.body.textContent).toContain("Read Scout");
      const done = {
        ...row,
        state: { idle: "end_turn" },
        endedMs: Date.now() - 4900,
        preview: "Only the answer",
      };
      const badge = buttonByLabel("Scout · " + m.sessions_status_running());
      await act(async () => badge.focus());
      await show([done]);
      expect(toggle().getAttribute("aria-expanded")).toBe("false");
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 150));
      });
      expect(buttonByLabel("Scout · " + m.sessions_status_done())).toBeNull();
      expect(
        document.activeElement?.closest("[data-session-chat-bottom]"),
      ).not.toBeNull();
      await click(toggle());
      expect(document.body.textContent).toContain("Only the answer");
      await show([row]);
      await show([{ ...done, preview: null }]);
      expect(toggle().getAttribute("aria-expanded")).toBe("true");
      expect(document.body.textContent).not.toContain("Only the answer");
      await show([{ ...row, state: "unknown", current: false }]);
      expect(document.body.textContent).toContain(m.sessions_status_unknown());
      await show([{ ...row, state: { idle: "error" } }]);
      await click(toggle());
      expect(toggle().textContent).toContain(m.sessions_status_error());
      expect(
        buttonByLabel("Scout · " + m.sessions_status_error()),
      ).not.toBeNull();
    },
  );

  peekTest(
    "delegation above Session Peek switches siblings, nests history and returns focus to the request",
    async () => {
      const locale = getLocale();
      setLocale("ru", { reload: false });
      try {
        const a = childRow("Alpha");
        const b = { ...childRow("Beta"), canCancel: true };
        const g = { ...childRow("Gamma", "Beta"), waiting: true };
        const rows = [a, b, g];
        const key = { agent: "codex", namespace: "native", sessionId: "root" };
        const show = await delegatedChat(false, rows, (id, publish) => {
          const snap = readSnapshot(key, "none", "none");
          publish({
            ...snap,
            items: [
              {
                ...snap.items[0],
                turnId: id,
                summary:
                  "History " + id + " [@plan.md](file:///project/plan.md)",
              },
            ],
          });
        });
        const dialogs = () =>
          document.querySelectorAll<HTMLElement>('[role="dialog"]');
        expect(
          buttonByLabel("Gamma · " + m.sessions_status_requires_action()),
        ).not.toBeNull();
        const bottom = document.querySelector("[data-session-chat-bottom]")!;
        expect(bottom.textContent).toContain("Next prompt");
        expect(bottom.querySelector("[data-child-badges]")?.textContent).not.toContain("Next prompt");
        const more = buttonByLabel(m.sessions_child_more({ count: 2 }));
        await click(more);
        await click(
          Array.from(document.querySelectorAll("[role=menuitem]")).find((el) =>
            el.textContent?.includes("Alpha"),
          ),
        );
        expect(dialogs()[1].textContent).toContain("History work:Alpha");
        await pressEscape(dialogs()[1].querySelector("button")!);
        expect(document.activeElement).toBe(more);
        const alpha = Array.from(document.querySelectorAll("button")).find(
          (el) => el.textContent?.includes("Inspect Alpha"),
        )!;
        await click(alpha);
        expect(dialogs()).toHaveLength(2);
        expect(buttonByText(m.sessions_child_stop())).toBeUndefined();
        await click(buttonByLabel(m.sessions_child_switch()));
        await click(
          Array.from(document.querySelectorAll("[role=menuitem]")).find((el) =>
            el.textContent?.includes("Beta"),
          ),
        );
        expect(dialogs()).toHaveLength(2);
        expect(dialogs()[1].textContent).toContain("History work:Beta");
        await click(buttonByText(m.sessions_child_stop()));
        expect(cancellations.at(-1)?.child).toBe("Beta");
        expect(dialogs()[1].textContent).toContain(
          m.sessions_child_uncertain(),
        );
        await click(
          Array.from(dialogs()[1].querySelectorAll("button")).find((el) =>
            el.textContent?.includes("Inspect Gamma"),
          ),
        );
        expect(dialogs()).toHaveLength(3);
        await click(
          dialogs()[2].querySelector('button[aria-label="plan.md"]')!,
        );
        expect(openedAttachments.at(-1)).toBe("/project/plan.md");
        await pressEscape(dialogs()[2].querySelector("button")!);
        expect(dialogs()).toHaveLength(2);
        await pressEscape(dialogs()[1].querySelector("button")!);
        expect(document.activeElement).toBe(alpha);
        expect(document.body.textContent).toContain("Retained draft");
        await show(rows, {
          id: "p",
          kind: "permission",
          title: "Allow?",
          options: [{ label: "No", id: "deny", kind: "reject_once" }],
          fields: [],
          state: "pending",
          child: "Gamma",
          remaining: 1,
        });
        await click(
          buttonByLabel("Gamma · " + m.sessions_status_requires_action()),
        );
        await click(buttonByText(m.sessions_child_answer()));
        expect(dialogs()).toHaveLength(1);
        expect(bottom.textContent).toContain("Next prompt");
        expect(document.activeElement?.textContent).toContain(
          m.sessions_child_from({ name: "Gamma" }),
        );
        expect(document.activeElement?.textContent).toContain(
          m.sessions_child_remaining({ count: 1 }),
        );
      } finally {
        setLocale(locale, { reload: false });
      }
    },
  );

  peekTest(
    "the session peek shows the Changes of the session's Space before Expand",
    async () => {
      spaceState.spaces = [
        { id: "docs", path: "/project/docs", name: "Docs", status: "ready" },
      ];
      try {
        listed = [
          session({
            id: "codex:docs",
            title: "Docs work",
            scopeKind: "space",
            spaceId: "docs",
            spacePath: "/project/docs",
          }),
        ];
        await mountPeek("/project", {
          sessionId: "codex:docs",
          launchId: null,
        });
        const bar = document.querySelector("[data-peek-top-bar]")!;
        const changes = bar.querySelector("[data-changes-trigger]")!;
        const expand = bar.querySelector(`[aria-label="${m.peek_expand()}"]`)!;
        expect(changes.getAttribute("aria-label")?.includes("Docs")).toBe(true);
        expect(
          Boolean(
            changes.compareDocumentPosition(expand) &
            Node.DOCUMENT_POSITION_FOLLOWING,
          ),
        ).toBe(true);
      } finally {
        spaceState.spaces = [];
      }
    },
  );

  peekTest(
    "the session peek top bar has Open with, then icon-only Expand and Close, and no empty menu",
    async () => {
      listed = [session({ id: "codex:bar", title: "Bar" })];
      const { openChanges } = await mountPeek("/p-bar", {
        sessionId: "codex:bar",
        launchId: null,
      });
      const bar = document.querySelector("[data-peek-top-bar]")!;
      // Without a Routine or a running terminal the ⋯ has nothing to offer.
      expect(
        bar.querySelector(`[aria-label="${m.sessions_action_more()}"]`),
      ).toBeNull();
      const openWith = bar.querySelector(
        `[aria-label="${m.external_open_with()}"]`,
      )!;
      const expand = bar.querySelector(`[aria-label="${m.peek_expand()}"]`)!;
      const close = bar.querySelector(`[aria-label="${m.peek_close()}"]`)!;
      expect([openWith, expand, close].every(Boolean)).toBe(true);
      expect(
        Boolean(
          openWith.compareDocumentPosition(expand) &
          Node.DOCUMENT_POSITION_FOLLOWING,
        ),
      ).toBe(true);
      expect(
        Boolean(
          expand.compareDocumentPosition(close) &
          Node.DOCUMENT_POSITION_FOLLOWING,
        ),
      ).toBe(true);
      expect(expand.textContent).toBe("");
      await click(close);
      expect(openChanges).toEqual([false]);
    },
  );

  peekTest(
    "the new session draft peek: New session on the left, Close on the right",
    async () => {
      const container = document.createElement("div");
      document.body.append(container);
      const root: Root = createRoot(container);
      mounted.push(root);
      const openChanges: boolean[] = [];
      await act(async () => {
        root.render(
          <TooltipProvider>
            <AgentSessionPeek
              target={null}
              draft={{ draftId: "draft-1", spacePath: "/p-draft" }}
              onOpenChange={(open) => openChanges.push(open)}
              onExpand={async () => true}
              onOpenRoutine={() => undefined}
            />
          </TooltipProvider>,
        );
      });
      await settle();
      const bar = document.querySelector<HTMLElement>("[data-peek-top-bar]")!;
      expect(bar.querySelector("[data-peek-identity]")?.textContent).toBe(
        m.sessions_new_title(),
      );
      expect(
        [...bar.querySelectorAll("button")].map((button) =>
          button.getAttribute("aria-label"),
        ),
      ).toEqual([m.peek_close()]);
      // The draft starts no terminal of its own.
      expect(
        [...document.querySelectorAll("button")].some((button) =>
          /terminal/i.test(button.textContent ?? ""),
        ),
      ).toBe(false);
      await click(buttonByLabel(m.peek_close()));
      expect(openChanges).toEqual([false]);
    },
  );

  peekTest(
    "viewing a history session does not resume it; continuing does once",
    async () => {
      listed = [session({ id: "codex:history", title: "History" })];
      commands.length = 0;
      await mountPeek("/p-history", {
        sessionId: "codex:history",
        launchId: null,
      });

      expect(document.body.textContent?.includes("History")).toBe(true);
      expect(commands.includes("agent_sessions_reenter")).toBe(false);
      expect(terminal()).toBeNull();

      await click(buttonByText(m.sessions_action_continue_in_terminal()));

      expect(
        commands.filter((command) => command === "agent_sessions_reenter"),
      ).toEqual(["agent_sessions_reenter"]);
      expect(terminal()?.dataset.terminal).toBe("pty-resume-codex:history");
      // Focus follows the explicit continue into the terminal.
      expect(terminal()?.dataset.autofocus).toBe("true");
    },
  );

  peekTest(
    "a session opens in the chat, which reads its history; its first send attaches it and sends once without a confirmation",
    async () => {
      const key = { agent: "codex", namespace: "native", sessionId: "read" };
      listed = [
        session({
          id: "codex:read",
          title: "Read",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      commands.length = 0;
      snapshotWriter = "none";
      openingOutcome = (intent) => {
        if (intent !== "read") snapshotWriter = "acp";
        return { outcome: "opened", session: key, liveness: "unknown" };
      };
      writeComposerDraft(sessionDraftKey("codex:read"), {
        parts: [{ type: "text", text: "Continue" }],
      });
      await mountPeek("/p-read", { sessionId: "codex:read", launchId: null });

      // Without a Svode writer the chat is the default; opening sends nothing.
      expect(openings).toEqual(["read"]);
      expect(commands.includes("agent_sessions_reenter")).toBe(false);
      expect(document.body.textContent?.includes("Earlier")).toBe(true);

      // The send itself attaches the session, then the message goes once.
      await click(buttonByLabel(m.sessions_chat_send()));
      expect(openings).toEqual(["read", "send"]);
      expect(
        document.body.textContent?.includes(m.sessions_chat_attach_title()),
      ).toBe(false);
      expect(
        commands.filter((command) => command === "agent_runtime_prompt"),
      ).toEqual(["agent_runtime_prompt"]);
    },
  );

  peekTest(
    "a first send while a turn is open waits for the inline confirmation, which sends once",
    async () => {
      const key = {
        agent: "grok-build",
        namespace: "native",
        sessionId: "open",
      };
      listed = [
        session({
          id: "grok-build:open",
          source: "grok-build",
          title: "Open",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      commands.length = 0;
      snapshotWriter = "none";
      openingOutcome = (intent) => {
        if (intent === "send") {
          return { outcome: "confirmation_required", turnOpen: true };
        }
        if (intent === "confirmed") snapshotWriter = "acp";
        return { outcome: "opened", session: key, liveness: "unknown" };
      };
      writeComposerDraft(sessionDraftKey("grok-build:open"), {
        parts: [{ type: "text", text: "Continue" }],
      });
      await mountPeek("/p-open", {
        sessionId: "grok-build:open",
        launchId: null,
      });

      await click(buttonByLabel(m.sessions_chat_send()));
      expect(openings).toEqual(["read", "send"]);
      expect(commands.includes("agent_runtime_prompt")).toBe(false);
      // The history stays; the card tells about the open turn.
      expect(document.body.textContent?.includes("Earlier")).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_attach_turn_open_description(),
        ),
      ).toBe(true);

      await click(buttonByText(m.sessions_chat_attach_confirm()));
      expect(openings).toEqual(["read", "send", "confirmed"]);
      expect(
        commands.filter((command) => command === "agent_runtime_prompt"),
      ).toEqual(["agent_runtime_prompt"]);
    },
  );

  peekTest(
    "attachments reach the agent as links where they were written, and a replayed link is a badge again",
    async () => {
      const key = { agent: "codex", namespace: "native", sessionId: "files" };
      listed = [
        session({
          id: "codex:files",
          title: "Files",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      prompts.length = 0;
      openedAttachments.length = 0;
      missingPaths.clear();
      missingPaths.add("/project/gone.md");
      snapshotWriter = "acp";
      openingOutcome = () => ({
        outcome: "opened",
        session: key,
        liveness: "free",
      });
      replayedMessage =
        "See [@plan.md](file:///project/plan.md) and [@gone.md](file:///project/gone.md)";
      writeComposerDraft(sessionDraftKey("codex:files"), {
        parts: [
          { type: "text", text: "Compare " },
          {
            type: "attachment",
            attachment: { path: "/project/notes.md", name: "Notes" },
          },
          { type: "text", text: " please" },
        ],
      });
      try {
        await mountPeek("/p-files", {
          sessionId: "codex:files",
          launchId: null,
        });

        // The replayed links are badges; the one whose file is gone is marked
        // and opens nothing.
        await click(buttonByLabel("plan.md"));
        expect(openedAttachments).toEqual(["/project/plan.md"]);
        await click(
          buttonByLabel(
            m.sessions_chat_attachment_unavailable_label({ name: "gone.md" }),
          ),
        );
        expect(openedAttachments).toEqual(["/project/plan.md"]);
        expect(document.body.textContent?.includes("[@plan.md]")).toBe(false);

        // The draft's badge sits in the field and goes as a link in place.
        expect(buttonByLabel("Notes") !== null).toBe(true);
        await click(buttonByLabel(m.sessions_chat_send()));
        expect(prompts).toEqual([
          [
            { type: "text", text: "Compare " },
            { type: "file", path: "/project/notes.md", name: "Notes" },
            { type: "text", text: " please" },
          ],
        ]);
      } finally {
        replayedMessage = "Earlier";
        missingPaths.clear();
      }
    },
  );

  peekTest(
    "while another process writes to a session the chat shows a snapshot, which Refresh reads again",
    async () => {
      const key = { agent: "claude", namespace: "native", sessionId: "busy" };
      listed = [
        session({
          id: "claude:busy",
          source: "claude",
          title: "Busy",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      commands.length = 0;
      snapshotWriter = "none";
      openingOutcome = () => ({
        outcome: "opened",
        session: key,
        liveness: "external_active",
      });
      await mountPeek("/p-busy", { sessionId: "claude:busy", launchId: null });

      // The history is read; the composer gives way to the manual fallback.
      expect(openings).toEqual(["read"]);
      expect(document.body.textContent?.includes("Earlier")).toBe(true);
      expect(
        document.body.textContent?.includes(m.sessions_chat_snapshot()),
      ).toBe(true);
      expect(buttonByLabel(m.sessions_chat_send())).toBeNull();
      expect(
        Boolean(buttonByText(m.sessions_action_copy_resume_command())),
      ).toBe(true);

      // Refresh reads the history again without attaching; the other
      // process has finished, so the chat may continue the session.
      replayedMessage = "Later";
      openingOutcome = () => ({
        outcome: "opened",
        session: key,
        liveness: "unknown",
      });
      try {
        await click(buttonByText(m.sessions_chat_snapshot_refresh()));
      } finally {
        replayedMessage = "Earlier";
      }
      expect(openings).toEqual(["read", "read"]);
      expect(document.body.textContent?.includes("Later")).toBe(true);
      expect(
        document.body.textContent?.includes(m.sessions_chat_snapshot()),
      ).toBe(false);
      expect(Boolean(buttonByLabel(m.sessions_chat_send()))).toBe(true);
      expect(commands.includes("agent_runtime_prompt")).toBe(false);
    },
  );

  peekTest(
    "without read-only evidence the chat loads history only on request",
    async () => {
      const key = { agent: "hermes", namespace: "native", sessionId: "own" };
      listed = [
        session({
          id: "hermes:own",
          source: "hermes",
          title: "Own",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      snapshotWriter = "acp";
      openingOutcome = (intent) =>
        intent !== "read"
          ? { outcome: "opened", session: key, liveness: "unknown" }
          : { outcome: "confirmation_required", turnOpen: false };
      await mountPeek("/p-own", { sessionId: "hermes:own", launchId: null });

      expect(openings).toEqual(["read"]);
      expect(document.body.textContent?.includes("Earlier")).toBe(false);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_load_history_description(),
        ),
      ).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_load_history_turn_open_description(),
        ),
      ).toBe(false);
      expect(Boolean(buttonByText(m.sessions_action_open_in_terminal()))).toBe(
        true,
      );

      await click(buttonByText(m.sessions_chat_load_history()));
      expect(openings).toEqual(["read", "confirmed"]);
      expect(document.body.textContent?.includes("Earlier")).toBe(true);
    },
  );

  peekTest(
    "loading the history of a session with an open turn warns that it may interrupt the turn",
    async () => {
      const key = {
        agent: "grok-build",
        namespace: "native",
        sessionId: "turn",
      };
      listed = [
        session({
          id: "grok-build:turn",
          source: "grok-build",
          title: "Turn",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      snapshotWriter = "acp";
      openingOutcome = (intent) =>
        intent !== "read"
          ? { outcome: "opened", session: key, liveness: "unknown" }
          : { outcome: "confirmation_required", turnOpen: true };
      await mountPeek("/p-turn", {
        sessionId: "grok-build:turn",
        launchId: null,
      });

      expect(openings).toEqual(["read"]);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_load_history_title(),
        ),
      ).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_load_history_turn_open_description(),
        ),
      ).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_load_history_description(),
        ),
      ).toBe(false);

      // The confirmation is of this one attempt: the session is attached.
      await click(buttonByText(m.sessions_chat_load_history()));
      expect(openings).toEqual(["read", "confirmed"]);
      expect(document.body.textContent?.includes("Earlier")).toBe(true);
    },
  );

  /** A session of a free agent in its Svode terminal, which the chat opens. */
  function terminalSession(
    id: string,
    overrides: Partial<ListedAgentSession> = {},
  ) {
    return session({
      id,
      title: "Terminal",
      runtime: { live: true, ptyId: `pty-${id}` },
      capabilities: { canResume: true, canOpenInChat: true },
      ...overrides,
    });
  }

  function opensChat(sessionId: string) {
    const key = { agent: "codex", namespace: "native", sessionId };
    openings.length = 0;
    commands.length = 0;
    closedPtys.length = 0;
    toasts.length = 0;
    snapshotWriter = "none";
    openingOutcome = () => ({
      outcome: "opened",
      session: key,
      liveness: "unknown",
    });
  }

  function confirmationDialog() {
    return document.querySelector<HTMLElement>("[role='alertdialog']");
  }

  function dialogButton(text: string) {
    return Array.from(confirmationDialog()!.querySelectorAll("button")).find(
      (button) => button.textContent?.trim() === text,
    );
  }

  /** The chat of the session is shown, and no second terminal was started. */
  function expectChatAfterTerminal(ptyId: string) {
    expect(closedPtys).toEqual([ptyId]);
    expect(terminal()).toBeNull();
    expect(openings).toEqual(["read"]);
    expect(document.body.textContent?.includes("Earlier")).toBe(true);
    expect(commands.includes("agent_sessions_reenter")).toBe(false);
  }

  peekTest(
    "Open in chat closes the terminal of a free agent without asking and opens the chat of the same session",
    async () => {
      listed = [terminalSession("codex:freeterm")];
      opensChat("freeterm");
      await mountPeek("/p-freeterm", {
        sessionId: "codex:freeterm",
        launchId: null,
      });
      expect(terminal()?.dataset.terminal).toBe("pty-codex:freeterm");

      // The chat is the available primary action of a session in its terminal.
      expect(primaryButton().getAttribute("aria-label")).toBe(
        m.sessions_action_open_in_chat(),
      );
      expect(primaryButton().disabled).toBe(false);
      await openOpenWith();
      const item = continuationItem("chat");
      expect(item?.getAttribute("aria-disabled")).toBe(null);
      expect(item?.textContent?.trim()).toBe(m.sessions_open_with_chat());
      await pressEscape(item!);

      await click(primaryButton());
      expect(confirmationDialog()).toBeNull();
      expectChatAfterTerminal("pty-codex:freeterm");
      expect(listed.length).toBe(1);
    },
  );

  peekTest(
    "Chat of Open with in the main area closes the terminal and opens the chat there",
    async () => {
      listed = [terminalSession("codex:mainterm")];
      opensChat("mainterm");
      await mountPeek(
        "/p-mainterm",
        { sessionId: "codex:mainterm", launchId: null },
        false,
        true,
      );

      await openOpenWith();
      await click(continuationItem("chat"));
      expect(confirmationDialog()).toBeNull();
      expectChatAfterTerminal("pty-codex:mainterm");
    },
  );

  peekTest(
    "Chat from the terminal of a working agent asks first; Cancel keeps the terminal",
    async () => {
      listed = [
        terminalSession("codex:workterm", {
          status: {
            state: "running",
            source: "native_status_reader",
            confidence: "approximate",
          },
        }),
      ];
      opensChat("workterm");
      await mountPeek("/p-workterm", {
        sessionId: "codex:workterm",
        launchId: null,
      });

      await click(primaryButton());
      const dialog = confirmationDialog();
      expect(
        dialog?.textContent?.includes(m.sessions_open_in_chat_confirm_title()),
      ).toBe(true);
      expect(
        dialog?.textContent?.includes(
          m.sessions_open_in_chat_confirm_interrupt(),
        ),
      ).toBe(true);
      expect(
        dialog?.textContent?.includes(
          m.sessions_open_in_chat_confirm_panel_tab(),
        ),
      ).toBe(false);

      await click(dialogButton(m.project_cancel()));
      expect(closedPtys).toEqual([]);
      expect(terminal()?.dataset.terminal).toBe("pty-codex:workterm");
      expect(openings).toEqual([]);

      await click(primaryButton());
      await click(dialogButton(m.sessions_open_in_chat_confirm_action()));
      expectChatAfterTerminal("pty-codex:workterm");
    },
  );

  peekTest(
    "Chat from a terminal panel tab asks that the tab closes with its shell, then opens the chat",
    async () => {
      listed = [terminalSession("claude:paneltab", { source: "claude" })];
      opensChat("paneltab");
      panelPtys.add("pty-claude:paneltab");
      try {
        await mountPeek("/p-paneltab", {
          sessionId: "claude:paneltab",
          launchId: null,
        });
        expect(
          document.body.textContent?.includes(
            m.sessions_terminal_in_panel_title(),
          ),
        ).toBe(true);

        await click(primaryButton());
        const dialog = confirmationDialog();
        expect(
          dialog?.textContent?.includes(
            m.sessions_open_in_chat_confirm_panel_tab(),
          ),
        ).toBe(true);
        expect(
          dialog?.textContent?.includes(
            m.sessions_open_in_chat_confirm_interrupt(),
          ),
        ).toBe(false);

        await click(dialogButton(m.sessions_open_in_chat_confirm_action()));
        expect(closedPtys).toEqual(["pty-claude:paneltab"]);
        expect(
          document.body.textContent?.includes(
            m.sessions_terminal_in_panel_title(),
          ),
        ).toBe(false);
        expect(openings).toEqual(["read"]);
        expect(document.body.textContent?.includes("Earlier")).toBe(true);
      } finally {
        panelPtys.clear();
      }
    },
  );

  peekTest(
    "a terminal that fails to close stays, with a toast, and the chat does not open",
    async () => {
      listed = [terminalSession("codex:stuckterm")];
      opensChat("stuckterm");
      closeTerminalFailure = new Error("kill failed");
      try {
        await mountPeek("/p-stuckterm", {
          sessionId: "codex:stuckterm",
          launchId: null,
        });
        await click(primaryButton());
      } finally {
        closeTerminalFailure = null;
      }
      expect(closedPtys).toEqual(["pty-codex:stuckterm"]);
      expect(toasts).toEqual([m.sessions_toast_close_terminal_failed()]);
      expect(terminal()?.dataset.terminal).toBe("pty-codex:stuckterm");
      expect(openings).toEqual([]);

      // The chat can be asked again.
      closedPtys.length = 0;
      await click(primaryButton());
      expectChatAfterTerminal("pty-codex:stuckterm");
    },
  );

  peekTest(
    "a session another process holds after its terminal closed shows that with the resume command",
    async () => {
      listed = [terminalSession("codex:heldterm")];
      opensChat("heldterm");
      openingOutcome = () => ({ outcome: "external_active" });
      await mountPeek("/p-heldterm", {
        sessionId: "codex:heldterm",
        launchId: null,
      });

      await click(primaryButton());
      expect(closedPtys).toEqual(["pty-codex:heldterm"]);
      expect(terminal()).toBeNull();
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_external_writer_title(),
        ),
      ).toBe(true);
      expect(
        Boolean(buttonByText(m.sessions_action_copy_resume_command())),
      ).toBe(true);
      expect(commands.includes("agent_sessions_reenter")).toBe(false);
    },
  );

  peekTest(
    "a chat that finds a Svode terminal writing leads back to it without asking to close it",
    async () => {
      listed = [
        session({
          id: "codex:racing",
          title: "Racing",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      openingOutcome = () => ({ outcome: "terminal_active" });
      await mountPeek("/p-racing", {
        sessionId: "codex:racing",
        launchId: null,
      });

      expect(
        document.body.textContent?.includes(
          m.sessions_chat_terminal_writer_title(),
        ),
      ).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_terminal_writer_description(),
        ),
      ).toBe(true);
      expect(Boolean(buttonByText(m.sessions_chat_show_terminal()))).toBe(true);
    },
  );

  peekTest(
    "the chat follows a session the runtime drives without opening it",
    async () => {
      const key = {
        agent: "codex",
        namespace: "native",
        sessionId: "driven",
      } as const;
      listed = [
        session({
          id: "codex:driven",
          title: "Driven",
          runtime: { live: true, acpSession: key },
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      snapshotWriter = "acp";
      snapshotTurn = "none";
      await mountPeek("/p-driven", {
        sessionId: "codex:driven",
        launchId: null,
      });

      expect(openings).toEqual([]);
      expect(document.body.textContent?.includes("Earlier")).toBe(true);
    },
  );

  peekTest("open in terminal is unavailable during a turn", async () => {
    const key = {
      agent: "codex",
      namespace: "native",
      sessionId: "busy",
    } as const;
    listed = [
      session({
        id: "codex:busy",
        title: "Busy",
        runtime: { live: true, acpSession: key },
        capabilities: { canResume: true, canOpenInChat: true },
      }),
    ];
    snapshotWriter = "acp";
    snapshotTurn = "running";
    await mountPeek("/p-busy", { sessionId: "codex:busy", launchId: null });

    await expectPrimaryUnavailable(
      m.sessions_action_open_in_svode_terminal(),
      m.sessions_chat_terminal_during_turn(),
    );
    await openOpenWith();
    const item = continuationItem("svode-terminal");
    expect(item?.getAttribute("aria-disabled")).toBe("true");
    expect(
      item?.textContent?.includes(m.sessions_chat_terminal_during_turn()),
    ).toBe(true);
    snapshotTurn = "none";
  });

  peekTest(
    "open in terminal releases the chat between turns, then resumes in the terminal",
    async () => {
      const key = {
        agent: "codex",
        namespace: "native",
        sessionId: "leave",
      } as const;
      listed = [
        session({
          id: "codex:leave",
          title: "Leave",
          runtime: { live: true, acpSession: key },
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      commands.length = 0;
      snapshotWriter = "acp";
      snapshotTurn = "none";
      await mountPeek("/p-leave", { sessionId: "codex:leave", launchId: null });

      await openOpenWith();
      await click(continuationItem("svode-terminal"));
      // The chat releases its writer before the terminal resumes the session.
      expect(
        commands.filter(
          (command) =>
            command === "agent_runtime_release_session" ||
            command === "agent_sessions_reenter",
        ),
      ).toEqual(["agent_runtime_release_session", "agent_sessions_reenter"]);
      expect(terminal()?.dataset.terminal).toBe("pty-resume-codex:leave");
    },
  );

  peekTest(
    "terminal actions of an agent without a terminal are inactive with the reason",
    async () => {
      const key = {
        agent: "custom-echo",
        namespace: "acp",
        sessionId: "own",
      } as const;
      listed = [
        session({
          id: "custom-echo:acp:own",
          source: "custom-echo",
          title: "Custom",
          resumeCommand: undefined,
          capabilities: { canResume: false, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      snapshotWriter = "none";
      snapshotTurn = "none";
      openingOutcome = () => ({
        outcome: "opened",
        session: key,
        liveness: "free",
      });
      await mountPeek("/p-custom", {
        sessionId: "custom-echo:acp:own",
        launchId: null,
      });

      expect(openings).toEqual(["read"]);
      await openOpenWith();
      const item = continuationItem("svode-terminal");
      expect(item?.getAttribute("aria-disabled")).toBe("true");
      expect(item?.textContent?.includes(m.sessions_chat_no_terminal())).toBe(
        true,
      );
    },
  );

  peekTest(
    "a session whose agent cannot start opens in its terminal with the reason",
    async () => {
      listed = [
        session({
          id: "codex:off",
          title: "Off",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openings.length = 0;
      commands.length = 0;
      openingOutcome = () => ({
        outcome: "unavailable",
        reason: { code: "disabled" },
      });
      await mountPeek("/p-off", { sessionId: "codex:off", launchId: null });

      const reason = document.querySelector("[data-slot='marker']");
      expect(
        reason?.textContent?.includes(m.settings_agents_state_disabled()),
      ).toBe(true);
      expect(
        Boolean(buttonByText(m.sessions_action_continue_in_terminal())),
      ).toBe(true);
      // Opening it in its terminal resumes nothing by itself.
      expect(commands.includes("agent_sessions_reenter")).toBe(false);

      // "Chat" tries the chat again.
      await openOpenWith();
      await click(continuationItem("chat"));
      expect(openings).toEqual(["read", "read"]);
    },
  );

  peekTest(
    "a session the chat cannot open stays in its terminal with the reason",
    async () => {
      listed = [session({ id: "codex:plain", title: "Plain" })];
      openings.length = 0;
      await mountPeek("/p-plain", { sessionId: "codex:plain", launchId: null });

      expect(openings).toEqual([]);
      expect(
        document.body.textContent?.includes(
          m.sessions_chat_unavailable_not_openable(),
        ),
      ).toBe(true);
    },
  );

  peekTest(
    "an IDE chat says to continue it in the IDE, and its Chat is unavailable with that reason",
    async () => {
      listed = [
        session({
          id: "cursor:ide:c1",
          source: "cursor",
          title: "IDE chat",
          status: {
            state: "unknown",
            source: "none",
            confidence: "approximate",
          },
          resumeCommand: undefined,
          capabilities: {
            canResume: false,
            canOpenInChat: false,
            continuesInIde: true,
          },
        }),
      ];
      openings.length = 0;
      await mountPeek("/p-ide", { sessionId: "cursor:ide:c1", launchId: null });

      expect(openings).toEqual([]);
      const reason = document.querySelector("[data-slot='marker']");
      // The test reads no agent registry, so the agent has the unknown label.
      expect(reason?.textContent).toBe(
        m.sessions_chat_unavailable_continues_in_ide({
          agent: m.agent_adapter_unknown(),
        }),
      );
      expect(
        Boolean(buttonByText(m.sessions_action_continue_in_terminal())),
      ).toBe(false);
      const ideReason = m.sessions_chat_unavailable_continues_in_ide({
        agent: m.agent_adapter_unknown(),
      });
      await expectPrimaryUnavailable(
        m.sessions_action_open_in_chat(),
        ideReason,
      );
      await openOpenWith();
      const chat = continuationItem("chat");
      expect(chat?.getAttribute("aria-disabled")).toBe("true");
      expect(chat?.textContent?.includes(ideReason)).toBe(true);
    },
  );

  peekTest("a peek opened to work in the terminal focuses it", async () => {
    listed = [
      session({
        id: "codex:focus",
        title: "Focus",
        runtime: { live: true, ptyId: "pty-focus" },
      }),
    ];
    await mountPeek(
      "/p-focus",
      { sessionId: "codex:focus", launchId: null },
      true,
    );
    expect(terminal()?.dataset.autofocus).toBe("true");
  });

  peekTest(
    "a session running in a terminal panel tab leads to the panel instead of a second terminal",
    async () => {
      listed = [
        session({
          id: "claude:panel",
          title: "Panel agent",
          runtime: { live: true, ptyId: "pty-panel" },
        }),
      ];
      panelPtys.add("pty-panel");
      try {
        await mountPeek("/p-panel", {
          sessionId: "claude:panel",
          launchId: null,
        });

        expect(document.body.textContent?.includes("Panel agent")).toBe(true);
        expect(terminal()).toBeNull();
        expect(
          document.body.textContent?.includes(
            m.sessions_terminal_in_panel_title(),
          ),
        ).toBe(true);

        await click(buttonByText(m.sessions_action_show_in_panel()));
        expect(shownPanelPtys).toEqual(["pty-panel"]);
      } finally {
        panelPtys.clear();
      }
    },
  );

  peekTest(
    "Esc in the terminal stays with the agent; Esc in the chrome closes",
    async () => {
      listed = [
        session({
          id: "codex:live",
          title: "Live",
          runtime: { live: true, ptyId: "pty-live" },
        }),
      ];
      const peek = await mountPeek("/p-esc", {
        sessionId: "codex:live",
        launchId: null,
      });

      expect(terminal()?.dataset.terminal).toBe("pty-live");
      expect(terminal()?.dataset.autofocus).toBe("false");

      await pressEscape(terminal()!);
      expect(peek.openChanges).toEqual([]);

      // Tab to a button of the top bar shows its tooltip; it does not hold
      // the Esc.
      await act(async () => buttonByLabel(m.external_open_with()).focus());
      await settle();
      expect(
        Boolean(document.querySelector('[data-slot="tooltip-content"]')),
      ).toBe(true);
      await pressEscape(buttonByLabel(m.external_open_with()));
      expect(peek.openChanges).toEqual([false]);
    },
  );

  peekTest("closing the terminal of a working agent asks first", async () => {
    listed = [
      session({
        id: "codex:busy",
        title: "Busy",
        status: {
          state: "running",
          source: "native_status_reader",
          confidence: "approximate",
        },
        runtime: { live: true, ptyId: "pty-busy" },
      }),
    ];
    closedPtys.length = 0;
    await mountPeek("/p-busy", {
      sessionId: "codex:busy",
      launchId: null,
    });

    await openMenu();
    await click(menuItem(m.sessions_action_close_terminal()));
    expect(closedPtys).toEqual([]);
    const dialog = document.querySelector("[role='alertdialog']");
    expect(
      dialog?.textContent?.includes(m.sessions_close_terminal_confirm_title()),
    ).toBe(true);

    const confirm = Array.from(dialog!.querySelectorAll("button")).find(
      (button) => button.textContent === m.sessions_action_close_terminal(),
    )!;
    await click(confirm);
    expect(closedPtys).toEqual(["pty-busy"]);
  });

  peekTest(
    "a terminal that ends while viewed offers to continue again",
    async () => {
      listed = [
        session({
          id: "codex:ending",
          title: "Ending",
          runtime: { live: true, ptyId: "pty-ending" },
        }),
      ];
      await mountPeek("/p-ending", {
        sessionId: "codex:ending",
        launchId: null,
      });
      expect(terminal()?.dataset.terminal).toBe("pty-ending");

      listed = [session({ id: "codex:ending", title: "Ending" })];
      await act(async () => exitListener?.("pty-ending"));
      await settle();

      expect(terminal()).toBeNull();
      expect(
        document.body.textContent?.includes(
          m.sessions_terminal_finished_title(),
        ),
      ).toBe(true);
      expect(
        Boolean(buttonByText(m.sessions_action_continue_in_terminal())),
      ).toBe(true);
    },
  );

  for (const main of [false, true]) {
    peekTest(`a delayed result from another copy cannot settle the ${main ? "main" : "peek"} target`, async () => {
      const target = { sessionId: "codex:old", launchId: null };
      const gate = Promise.withResolvers<void>();
      try {
        listGate = gate.promise;
        readCatalog = () => listResult([session({ id: target.sessionId, title: "Other copy" })]);
        await mountPeek("/other", target, false, main);
        for (const root of mounted.splice(0)) {
          await act(async () => root.unmount());
        }
        listGate = null;
        readCatalog = () => ({ ...listResult([]), sources: [] });
        await mountPeek("/project", target, false, main);
        await act(async () => gate.resolve());
        await settle();
        expect(document.body.textContent).toContain(m.sessions_source_unavailable_title());
        expect(document.body.textContent).not.toContain("Other copy");
        expect(document.body.textContent).not.toContain(m.sessions_missing_title());
      } finally {
        readCatalog = null;
        listGate = null;
        gate.resolve();
      }
    });

    peekTest(`local ${main ? "main" : "peek"} waits for its own source and retries without sending`, async () => {
      const locale = getLocale();
      const gate = Promise.withResolvers<void>();
      const key = "codex:previous";
      const fresh = listResult([]);
      const report = fresh.sources[0]!;
      const stale = { ...report, status: "stale" };
      const other = { ...stale, source: "claude-code" };
      let failed = 0;
      commands.length = 0;
      prompts.length = 0;
      listed = [];
      try {
        await setLocale(main ? "en" : "ru", { reload: false });
        listGate = gate.promise;
        readCatalog = () => {
          failed++;
          throw new Error("source unavailable");
        };
        await mountPeek("/project", { sessionId: key, launchId: null }, false, main);
        expect(document.querySelector("[data-slot=skeleton]")).not.toBeNull();
        expect(document.body.textContent).not.toContain(m.sessions_missing_title());
        listGate = null;
        await act(async () => gate.resolve());
        await settle();
        expect(failed).toBeGreaterThanOrEqual(2);
        const unavailable = () => {
          expect(document.body.textContent).toContain(m.sessions_source_unavailable_title());
          expect(document.body.textContent).not.toContain(m.sessions_missing_title());
          expect(document.body.textContent).not.toContain(m.runtime_error_connection_unavailable());
        };
        unavailable();
        for (const result of [
          { ...fresh, cache: { mode: "stale-snapshot" } },
          { ...fresh, sources: [] },
          { ...fresh, sources: [stale], status: "partial" },
          { ...fresh, sources: [{ ...report, readAt: undefined }] },
          { ...fresh, sources: [{ ...report, counts: { ...report.counts, incompleteCandidates: 1 } }] },
          { ...fresh, sources: [{ ...report, diagnostics: [{ code: "acp-list-truncated" }] }] },
          { ...fresh, sourceLists: [{ ...fresh, sources: [] }, fresh] },
        ]) {
          readCatalog = () => result;
          await listAgain([]);
          unavailable();
        }
        readCatalog = () => ({ ...fresh, status: "partial", sources: [report, other] });
        await listAgain([]);
        expect(document.body.textContent).toContain(m.sessions_missing_title());
        readCatalog = () => ({ ...fresh, sources: [] });
        await listAgain([]);
        unavailable();
        readCatalog = () => listResult([
          session({ id: "codex:canonical", aliasIds: [key], title: "Recovered" }),
        ]);
        await click(buttonByText(m.sessions_action_retry()));
        expect(commands).toContain("agent_sessions_refresh");
        expect(document.body.textContent).toContain("Recovered");
        expect(prompts).toEqual([]);
        expect(commands).not.toContain("agent_sessions_reenter");
      } finally {
        readCatalog = null;
        listGate = null;
        gate.resolve();
        await setLocale(locale, { reload: false });
      }
    });
  }

  peekTest(
    "a session missing from the catalog says so after a fresh list",
    async () => {
      listed = [];
      commands.length = 0;
      await mountPeek("/p-missing", {
        sessionId: "codex:gone",
        launchId: null,
      });

      expect(
        document.body.textContent?.includes(m.sessions_missing_title()),
      ).toBe(true);
      expect(
        commands.filter((command) => command === "agent_sessions_list")
          .length >= 2,
      ).toBe(true);
    },
  );

  peekTest(
    "a Routine's terminal says why it is not the chat, for each reason, in en and ru",
    async () => {
      const original = getLocale();
      const reasons = [
        [
          "chat_unavailable",
          () => m.sessions_routine_terminal_chat_unavailable(),
        ],
        [
          "binding_not_acp",
          () => m.sessions_routine_terminal_binding_not_acp(),
        ],
        [
          "acp_failed_before_prompt",
          () => m.sessions_routine_terminal_acp_failed(),
        ],
      ] as const;
      try {
        for (const locale of ["en", "ru"] as const) {
          await setLocale(locale, { reload: false });
          for (const [reason, text] of reasons) {
            const id = `codex:${locale}-${reason}`;
            listed = [
              session({
                id,
                title: "Routine in terminal",
                launchId: `launch-${locale}-${reason}`,
                runtime: { live: true, ptyId: `pty-${locale}-${reason}` },
              }),
            ];
            routineLinks = [
              routineLink(`launch-${locale}-${reason}`, id, {
                transport: "terminal",
                reason,
                detail: "codex declares no ACP effort none",
              }),
            ];
            await mountPeek(`/p-${locale}-${reason}`, {
              sessionId: id,
              launchId: `launch-${locale}-${reason}`,
            });

            expect(terminal()?.dataset.terminal).toBe(
              `pty-${locale}-${reason}`,
            );
            expect(document.body.textContent?.includes(text())).toBe(true);
            expect(
              document.body.textContent?.includes(
                "codex declares no ACP effort none",
              ),
            ).toBe(true);
            for (const root of mounted.splice(0)) {
              await act(async () => root.unmount());
            }
            document.body.innerHTML = "";
          }
        }
        expect(String(m.sessions_routine_terminal_chat_unavailable())).toBe(
          "Рутина запущена в терминале: чат недоступен агенту",
        );
      } finally {
        routineLinks = [];
        await setLocale(original, { reload: false });
      }
    },
  );

  peekTest("the reason leaves with the Routine's terminal", async () => {
    listed = [
      session({
        id: "codex:routine-ending",
        title: "Routine ending",
        launchId: "launch-ending",
        runtime: { live: true, ptyId: "pty-routine-ending" },
      }),
    ];
    routineLinks = [
      routineLink("launch-ending", "codex:routine-ending", {
        transport: "terminal",
        reason: "chat_unavailable",
        detail: null,
      }),
    ];
    try {
      await mountPeek("/p-routine-ending", {
        sessionId: "codex:routine-ending",
        launchId: "launch-ending",
      });
      expect(
        document.body.textContent?.includes(
          m.sessions_routine_terminal_chat_unavailable(),
        ),
      ).toBe(true);

      listed = [
        session({
          id: "codex:routine-ending",
          title: "Routine ending",
          launchId: "launch-ending",
        }),
      ];
      await act(async () => exitListener?.("pty-routine-ending"));
      await settle();

      expect(terminal()).toBeNull();
      expect(
        document.body.textContent?.includes(
          m.sessions_routine_terminal_chat_unavailable(),
        ),
      ).toBe(false);
    } finally {
      routineLinks = [];
    }
  });

  peekTest(
    "no reason shows for a manual terminal or a Routine run without one",
    async () => {
      const reasons = [
        m.sessions_routine_terminal_chat_unavailable(),
        m.sessions_routine_terminal_binding_not_acp(),
        m.sessions_routine_terminal_acp_failed(),
      ];
      listed = [
        session({
          id: "codex:manual-terminal",
          title: "Manual terminal",
          runtime: { live: true, ptyId: "pty-manual" },
        }),
        session({
          id: "codex:old-routine",
          title: "Old routine",
          launchId: "launch-old",
          runtime: { live: true, ptyId: "pty-old" },
        }),
      ];
      routineLinks = [
        routineLink("launch-old", "codex:old-routine", {
          transport: "terminal",
          reason: null,
          detail: null,
        }),
      ];
      try {
        await mountPeek("/p-manual-terminal", {
          sessionId: "codex:manual-terminal",
          launchId: null,
        });
        expect(terminal()?.dataset.terminal).toBe("pty-manual");
        expect(
          reasons.some((text) => document.body.textContent?.includes(text)),
        ).toBe(false);
        for (const root of mounted.splice(0)) {
          await act(async () => root.unmount());
        }
        document.body.innerHTML = "";

        await mountPeek("/p-old-routine", {
          sessionId: "codex:old-routine",
          launchId: "launch-old",
        });
        expect(terminal()?.dataset.terminal).toBe("pty-old");
        expect(
          reasons.some((text) => document.body.textContent?.includes(text)),
        ).toBe(false);
      } finally {
        routineLinks = [];
      }
    },
  );

  peekTest("the open Routine keeps its answer across a catalogue gap and retries a refusal only on demand", async () => {
    const key = { agent: "codex", namespace: "native", sessionId: "run" } as const;
    const target = {
      sessionId: "codex:run",
      launchId: "launch-run",
      routine: {
        projectPath: "/project",
        routineRunId: "run",
        ownerPath: ".",
        ownerKind: "registered_space" as const,
        spaceId: "root",
      },
    };
    const done = session({
      id: target.sessionId,
      owner: routineOwner,
      runtime: { live: false, acpSession: key },
      capabilities: { canResume: false, canOpenInChat: true },
    });
    const closed = { ...done, runtime: { live: false } };
    listed = [{
      ...done,
      status: { state: "running", source: "svode_runtime", confidence: "exact" },
    }];
    const first = Promise.withResolvers<void>();
    const reads: unknown[] = [];
    routineRefresh = async (payload) => {
      reads.push(payload.routineTarget);
      if (reads.length === 1) await first.promise;
      if (reads.length === 2) throw Error("Provider refused the read");
      return { ...listResult([closed]), owner: routineOwner };
    };
    const before = readSnapshot(key, "acp", "running");
    const after = readSnapshot(key, "acp", "none");
    const answer = {
      ...after,
      seq: 1,
      items: [...after.items, {
        ...after.items[0], kind: "agent_message", id: "a1", summary: "Routine answer", media: [],
      }],
    };
    let finish: (() => void) | undefined;
    delegated = (_, publish) => {
      publish(finish ? answer : before);
      finish = () => publish(answer);
    };
    const previousOpening = openingOutcome;
    const previousOwner = routineOwner;
    openingOutcome = () => ({ outcome: "opened", session: key, liveness: "free" });
    openings.length = 0;
    commands.length = 0;
    prompts.length = 0;
    try {
      await mountPeek("/project", target, false, true);
      await act(async () => finish?.());
      await listAgain([done]);
      expect(reads).toEqual([]);
      const answerNode = Array.from(document.querySelectorAll("p")).find(
        (node) => node.textContent === "Routine answer",
      );
      expect(answerNode).toBeDefined();
      await listAgain([]);
      await listAgain([]);
      expect(reads).toEqual([{
        sessionId: target.sessionId,
        launchId: target.launchId,
        routineRunId: "run",
        ownerPath: ".",
        ownerKind: "registered_space",
        spaceId: "root",
      }]);
      expect(answerNode?.isConnected).toBe(true);
      expect(commands).not.toContain("agent_runtime_unsubscribe");
      await act(async () => first.resolve());
      await settle();
      await listAgain([]);
      expect(reads).toHaveLength(1);
      expect(document.body.textContent).toContain("Routine answer");
      expect(openings).toEqual(["read"]);

      // A full list restores the row. A new gap may now be checked once.
      await listAgain([closed]);
      await listAgain([]);
      await listAgain([]);
      expect(reads).toHaveLength(2);
      expect(document.body.textContent).toContain(m.sessions_chat_unavailable());
      expect(document.body.textContent).not.toContain("Routine answer");
      await click(buttonByText(m.sessions_source_retry()));
      expect(reads).toHaveLength(3);
      expect(document.body.textContent).toContain("Routine answer");
      expect(openings).toEqual(["read", "read"]);
      expect(prompts).toEqual([]);
      expect(commands).not.toContain("agent_sessions_reenter");
      expect(commands).not.toContain("routines_dispatch_manual");

      // Even if the next participant has the same id, read their own chat.
      routineOwner = { ...routineOwner, participantId: "next-owner" };
      delegated = (_, publish) => publish(after);
      await listAgain([{ ...closed, owner: routineOwner }]);
      expect(document.body.textContent).not.toContain("Routine answer");
      expect(document.body.textContent).toContain("Earlier");
      expect(openings).toEqual(["read", "read", "read"]);
    } finally {
      routineOwner = previousOwner;
      openingOutcome = previousOpening;
      routineRefresh = null;
    }
  });

  peekTest("a settled Routine can retry its exact cold target before Sessions opens", async () => {
    const projectPath = "/p-routine-cold-target";
    const sessionId = "codex:completed-routine";
    const launchId = "launch-cold-routine";
    const routine = {
      projectPath,
      routineRunId: "run-cold-routine",
      ownerPath: ".",
      ownerKind: "registered_space" as const,
      spaceId: "root",
    };
    listed = [];
    commands.length = 0;
    let attempts = 0;
    routineRefresh = (payload) => {
      expect(payload.routineTarget).toEqual({
        sessionId,
        launchId,
        routineRunId: routine.routineRunId,
        ownerPath: ".",
        ownerKind: "registered_space",
        spaceId: "root",
      });
      attempts += 1;
      if (attempts === 1) throw Error("Provider is temporarily unavailable");
      return {
        ...listResult([session({ id: sessionId, title: "Completed Routine" })]),
        owner: routineOwner,
      };
    };
    try {
      await mountPeek(projectPath, { sessionId, launchId, routine });
      expect(document.body.textContent).not.toContain(m.sessions_missing_title());
      const retry = Array.from(document.querySelectorAll("button")).find(
        (button) => button.textContent === m.sessions_source_retry(),
      );
      expect(retry).toBeDefined();
      await act(async () => { retry?.click(); });
      await settle();
      expect(attempts).toBe(2);
      expect(document.body.textContent).toContain("Completed Routine");
      expect(commands).not.toContain("agent_sessions_hold_catalog");
    } finally {
      routineRefresh = null;
    }
  });

  peekTest(
    "a Routine link opens its ACP session in the chat, which names the Routine without a reason",
    async () => {
      const key = {
        agent: "codex",
        namespace: "native",
        sessionId: "routine-acp",
      } as const;
      listed = [
        session({
          id: "codex:routine-acp",
          title: "Routine over ACP",
          runtime: { live: true, acpSession: key },
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      // An ACP launch carries no launch id: the run names its session.
      routineLinks = [
        routineLink("launch-acp", "codex:routine-acp", { transport: "acp" }),
      ];
      openings.length = 0;
      snapshotWriter = "acp";
      snapshotTurn = "none";
      try {
        // "Open session" of the Routine addresses the run's launch.
        await mountPeek("/p-routine-acp", {
          sessionId: "codex:routine-acp",
          launchId: "launch-acp",
        });

        expect(openings).toEqual([]);
        expect(terminal()).toBeNull();
        expect(document.body.textContent?.includes("Earlier")).toBe(true);
        expect(
          [
            m.sessions_routine_terminal_chat_unavailable(),
            m.sessions_routine_terminal_binding_not_acp(),
            m.sessions_routine_terminal_acp_failed(),
          ].some((text) => document.body.textContent?.includes(text)),
        ).toBe(false);
        await openMenu();
        expect(menuTexts()).toEqual([m.sessions_action_open_routine()]);
      } finally {
        routineLinks = [];
      }
    },
  );

  peekTest(
    "the session peek top bar shows the agent, title and status · time, then the menu, Expand and Close",
    async () => {
      listed = [session({ id: "codex:identity", title: "Identity" })];
      await mountPeek("/p-identity", {
        sessionId: "codex:identity",
        launchId: null,
      });
      const bar = document.querySelector("[data-peek-top-bar]")!;
      const identity = bar.querySelector<HTMLElement>("[data-peek-identity]")!;
      expect(identity.textContent).toBe("Identity");
      // The agent's brand icon.
      expect(Boolean(identity.querySelector("img"))).toBe(true);
      const status = bar.querySelector<HTMLElement>("[data-session-status]")!;
      expect(status.textContent?.startsWith(m.sessions_status_done())).toBe(
        true,
      );
      expect(Boolean(status.querySelector("time"))).toBe(true);
      expect(
        bar.querySelector(`[aria-label="${m.sessions_action_more()}"]`),
      ).toBeNull();
      expectInOrder([
        identity,
        status,
        primaryButton(),
        buttonByLabel(m.external_open_with()),
        buttonByLabel(m.peek_expand()),
        buttonByLabel(m.peek_close()),
      ]);
      expectNoContentHeader("Identity");

      await click(status);
      const metadata = document.querySelector("[data-slot=popover-content]")!;
      for (const text of [
        m.sessions_metadata(),
        m.sessions_metadata_scope(),
        m.sessions_metadata_status_source(),
        "/project",
        "identity",
      ]) {
        expect(metadata.textContent?.includes(text)).toBe(true);
      }
      await pressEscape(metadata as HTMLElement);

      // The peek has the continuation group only, without the project.
      await openOpenWith();
      expect(openWithEntries()).toEqual([
        "chat",
        "terminal:terminal",
        "terminal:iterm2",
        "copy-resume-command",
      ]);
    },
  );

  peekTest(
    "a missing session is named a session in the peek, without status",
    async () => {
      listed = [];
      await mountPeek("/p-missing-identity", {
        sessionId: "codex:gone-identity",
        launchId: null,
      });
      const bar = document.querySelector("[data-peek-top-bar]")!;
      expect(bar.querySelector("[data-peek-identity]")?.textContent).toBe(
        m.sessions_peek_title(),
      );
      expect(bar.querySelector("[data-session-status]")).toBeNull();
      expect(bar.querySelector("[data-slot=skeleton]")).toBeNull();
    },
  );

  peekTest(
    "while the session is checked the peek identity waits as a skeleton",
    async () => {
      listed = [session({ id: "codex:checked", title: "Checked" })];
      let release = () => {};
      listGate = new Promise((resolve) => {
        release = resolve;
      });
      try {
        await mountPeek("/p-checked", {
          sessionId: "codex:checked",
          launchId: null,
        });
        const bar = document.querySelector("[data-peek-top-bar]")!;
        expect(Boolean(bar.querySelector("[data-slot=skeleton]"))).toBe(true);
        expect(bar.querySelector("[data-peek-identity]")).toBeNull();
        expect(bar.querySelector("[data-session-status]")).toBeNull();
      } finally {
        listGate = null;
        release();
      }
      await settle();
      const bar = document.querySelector("[data-peek-top-bar]")!;
      expect(bar.querySelector("[data-peek-identity]")?.textContent).toBe(
        "Checked",
      );
      expect(bar.querySelector("[data-slot=skeleton]")).toBeNull();
    },
  );

  peekTest(
    "a session in the main area gives the top bar its identity, status and menu, and has no header of its own",
    async () => {
      listed = [
        session({
          id: "codex:main-chat",
          title: "Main chat",
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      openingOutcome = () => ({
        outcome: "opened",
        session: {
          agent: "codex",
          namespace: "native",
          sessionId: "main-chat",
        },
        liveness: "unknown",
      });
      snapshotWriter = "none";
      snapshotTurn = "none";
      try {
        await mountPeek(
          "/p-main-chat",
          { sessionId: "codex:main-chat", launchId: null },
          false,
          true,
        );
        const header =
          document.querySelector<HTMLElement>("[data-main-header]")!;
        expect(header.dataset.space).toBe("/project");
        const page = header.querySelector("[data-slot=breadcrumb-page]")!;
        expect(page.textContent).toBe("Main chat");
        expect(Boolean(page.querySelector("img"))).toBe(true);
        const status = header.querySelector<HTMLElement>(
          "[data-session-status]",
        )!;
        expect(
          header.querySelector(`[aria-label="${m.sessions_action_more()}"]`),
        ).toBeNull();
        expectInOrder([page, status, primaryButton()]);
        expectNoContentHeader("Main chat");
        // The chat shows the session.
        expect(document.body.textContent?.includes("Earlier")).toBe(true);

        await click(status);
        expect(
          document
            .querySelector("[data-slot=popover-content]")
            ?.textContent?.includes(m.sessions_metadata()),
        ).toBe(true);
        await pressEscape(
          document.querySelector<HTMLElement>("[data-slot=popover-content]")!,
        );

        // The continuation group leads, the project applications follow it.
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.sessions_action_open_in_svode_terminal(),
        );
        await openOpenWith();
        expect(openWithEntries()).toEqual([
          "svode-terminal",
          "terminal:terminal",
          "terminal:iterm2",
          "copy-resume-command",
          "separator",
          "app:file_manager",
          "app:terminal",
          "app:iterm2",
        ]);
      } finally {
        openingOutcome = () => ({ outcome: "unsupported" });
      }
    },
  );

  peekTest(
    "a session in its terminal keeps Close terminal in the main area menu",
    async () => {
      listed = [
        session({
          id: "codex:main-term",
          title: "Main terminal",
          runtime: { live: true, ptyId: "pty-main-term" },
        }),
      ];
      await mountPeek(
        "/p-main-term",
        { sessionId: "codex:main-term", launchId: null },
        false,
        true,
      );
      expect(terminal()?.dataset.terminal).toBe("pty-main-term");
      const header = document.querySelector("[data-main-header]")!;
      expect(
        header.querySelector("[data-slot=breadcrumb-page]")?.textContent,
      ).toBe("Main terminal");
      expect(Boolean(header.querySelector("[data-session-status]"))).toBe(true);
      expectNoContentHeader("Main terminal");

      await openMenu();
      expect(menuTexts()).toEqual([m.sessions_action_close_terminal()]);
    },
  );

  peekTest(
    "a Routine session keeps Open routine in the main area menu",
    async () => {
      const key = {
        agent: "codex",
        namespace: "native",
        sessionId: "main-routine",
      } as const;
      listed = [
        session({
          id: "codex:main-routine",
          title: "Main routine",
          runtime: { live: true, acpSession: key },
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      routineLinks = [
        routineLink("launch-main", "codex:main-routine", { transport: "acp" }),
      ];
      snapshotWriter = "acp";
      snapshotTurn = "none";
      try {
        await mountPeek(
          "/p-main-routine",
          { sessionId: "codex:main-routine", launchId: "launch-main" },
          false,
          true,
        );
        expect(
          document.querySelector(
            "[data-main-header] [data-slot=breadcrumb-page]",
          )?.textContent,
        ).toBe("Main routine");
        expectNoContentHeader("Main routine");
        await openMenu();
        expect(menuTexts()).toEqual([m.sessions_action_open_routine()]);
      } finally {
        routineLinks = [];
        snapshotWriter = "none";
      }
    },
  );

  peekTest(
    "Open with repeats the chosen external terminal after a restart; the pair takes it back",
    async () => {
      const key = {
        agent: "codex",
        namespace: "native",
        sessionId: "choice",
      } as const;
      listed = [
        session({
          id: "codex:choice",
          title: "Choice",
          runtime: { live: true, acpSession: key },
          capabilities: { canResume: true, canOpenInChat: true },
        }),
      ];
      snapshotWriter = "acp";
      snapshotTurn = "none";
      const copied: string[] = [];
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { writeText: async (text: string) => void copied.push(text) },
      });
      openedApps.length = 0;
      commands.length = 0;
      const target = { sessionId: "codex:choice", launchId: null };
      try {
        await mountPeek("/p-choice", target);
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.sessions_action_open_in_svode_terminal(),
        );

        // Copying the resume command never becomes primary.
        await openOpenWith();
        await click(continuationItem("copy-resume-command"));
        expect(copied).toEqual(["codex resume abc"]);
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.sessions_action_open_in_svode_terminal(),
        );

        // An external terminal opens the session cwd and becomes primary.
        await openOpenWith();
        await click(
          document.querySelector<HTMLElement>(
            "[data-session-terminal='iterm2']",
          )!,
        );
        expect(openedApps).toEqual([
          {
            projectPath: "/project",
            app: "iterm2",
            sourceProjectPath: "/project",
            sessionId: "codex:choice",
          },
        ]);
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.external_open_in({ name: "iTerm2" }),
        );

        // The choice is kept on the device, also for the main area.
        for (const root of mounted.splice(0)) {
          await act(async () => root.unmount());
        }
        document.body.innerHTML = "";
        await mountPeek("/p-choice", target, false, true);
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.external_open_in({ name: "iTerm2" }),
        );
        await click(primaryButton());
        expect(openedApps).toEqual([
          {
            projectPath: "/project",
            app: "iterm2",
            sourceProjectPath: "/project",
            sessionId: "codex:choice",
          },
          {
            projectPath: "/project",
            app: "iterm2",
            sourceProjectPath: "/project",
            sessionId: "codex:choice",
          },
        ]);

        // Choosing the Svode terminal forgets it: the chat of the pair is primary.
        await openOpenWith();
        await click(continuationItem("svode-terminal"));
        expect(commands.includes("agent_sessions_reenter")).toBe(true);
        expect(terminal()?.dataset.terminal).toBe("pty-resume-codex:choice");
        expect(primaryButton().getAttribute("aria-label")).toBe(
          m.sessions_action_open_in_chat(),
        );
      } finally {
        snapshotWriter = "none";
        Reflect.deleteProperty(navigator, "clipboard");
      }
    },
  );

  peekTest(
    "a missing or checked session in the main area names itself or waits as a skeleton",
    async () => {
      listed = [];
      await mountPeek(
        "/p-main-missing",
        { sessionId: "codex:main-gone", launchId: null },
        false,
        true,
      );
      let header = document.querySelector<HTMLElement>("[data-main-header]")!;
      expect(header.dataset.space).toBe("/project");
      expect(
        header.querySelector("[data-slot=breadcrumb-page]")?.textContent,
      ).toBe(m.sessions_peek_title());
      expect(header.querySelector("[data-session-status]")).toBeNull();
      expect(
        document.body.textContent?.includes(m.sessions_missing_title()),
      ).toBe(true);
      for (const root of mounted.splice(0)) {
        await act(async () => root.unmount());
      }
      document.body.innerHTML = "";

      listed = [session({ id: "codex:main-checked", title: "Main checked" })];
      let release = () => {};
      listGate = new Promise((resolve) => {
        release = resolve;
      });
      try {
        await mountPeek(
          "/p-main-checked",
          { sessionId: "codex:main-checked", launchId: null },
          false,
          true,
        );
        header = document.querySelector<HTMLElement>("[data-main-header]")!;
        expect(Boolean(header.querySelector("[data-slot=skeleton]"))).toBe(
          true,
        );
        expect(header.querySelector("[data-slot=breadcrumb-page]")).toBeNull();
      } finally {
        listGate = null;
        release();
      }
      await settle();
      header = document.querySelector<HTMLElement>("[data-main-header]")!;
      expect(
        header.querySelector("[data-slot=breadcrumb-page]")?.textContent,
      ).toBe("Main checked");
    },
  );

  /** Opens a session in the peek of the following harness, a new opening. */
  let openFollowingPeek: (target: AgentSessionTarget) => void = () => {};

  /**
   * The main area and the peek as the shell hosts them: a terminal follow
   * rewrites their targets and keeps their openings.
   */
  function FollowingHarness({
    projectPath,
    main,
  }: {
    projectPath: string;
    main: AgentSessionTarget;
  }) {
    useAgentSessionCatalogLifecycle(projectPath);
    const load = useAgentSessionCatalog((state) => state.load);
    useEffect(() => {
      reloadCatalog = load;
    }, [load]);
    const [hosts, setHosts] = useState<{
      main: AgentSessionTarget;
      peek: AgentSessionTarget | null;
      peekOpening: number;
    }>({ main, peek: null, peekOpening: 0 });
    useEffect(() => {
      openFollowingPeek = (peek) =>
        setHosts((current) => ({
          ...current,
          peek,
          peekOpening: current.peekOpening + 1,
        }));
      return subscribeAgentSessionTerminalFollow((follow) =>
        setHosts((current) => ({
          ...current,
          main: follow(current.main) ?? current.main,
          peek: current.peek && (follow(current.peek) ?? current.peek),
        })),
      );
    }, []);
    return (
      <TooltipProvider>
        <AgentSessionMainSurface
          target={hosts.main}
          openingKey={1}
          focus={false}
          onOpenRoutine={() => undefined}
          renderHeader={({ current }) => <div data-main-header>{current}</div>}
        />
        <AgentSessionPeek
          target={hosts.peek}
          openingKey={hosts.peekOpening}
          onOpenChange={() => undefined}
          onExpand={async () => true}
          onOpenRoutine={() => undefined}
        />
      </TooltipProvider>
    );
  }

  async function mountFollowing(projectPath: string, main: AgentSessionTarget) {
    const container = document.createElement("div");
    document.body.append(container);
    const root: Root = createRoot(container);
    mounted.push(root);
    await act(async () => {
      root.render(<FollowingHarness projectPath={projectPath} main={main} />);
    });
    await settle();
  }

  async function listAgain(sessions: ListedAgentSession[]) {
    listed = sessions;
    await act(async () => {
      await reloadCatalog();
    });
    await settle();
  }

  function mainTitle() {
    return document.querySelector(
      "[data-main-header] [data-slot=breadcrumb-page] .truncate",
    )?.textContent;
  }

  function peekTitle() {
    return document.querySelector("[data-peek-identity] [title]")?.textContent;
  }

  function terminalIn(selector: string) {
    return document.querySelector<HTMLElement>(`${selector} [data-terminal]`);
  }

  peekTest(
    "the main area follows its terminal to the session its agent went on to, in place",
    async () => {
      const previous = session({
        id: "claude:old",
        source: "claude",
        title: "Old dialog",
        runtime: { ptyId: "pty-follow", live: true },
      });
      listed = [previous];
      commands.length = 0;
      await mountFollowing("/p-follow-main", {
        sessionId: "claude:old",
        launchId: null,
      });
      expect(mainTitle()).toBe("Old dialog");
      const shown = terminal();
      expect(shown?.dataset.terminal).toBe("pty-follow");

      // The read-model lists the terminal at the new session after `/clear`.
      await listAgain([
        { ...previous, runtime: undefined },
        session({
          id: "claude:new",
          source: "claude",
          title: "New dialog",
          runtime: { ptyId: "pty-follow", live: true },
        }),
      ]);
      expect(mainTitle()).toBe("New dialog");
      // The same terminal, not mounted again, and no new PTY.
      expect(terminal() === shown).toBe(true);
      expect(commands.includes("agent_sessions_reenter")).toBe(false);

      // After the turn of the new session it stays the main area session.
      await listAgain([
        { ...previous, runtime: undefined },
        session({
          id: "claude:new",
          source: "claude",
          title: "New dialog",
          status: {
            state: "idle",
            stopReason: "end_turn",
            source: "native_status_reader",
            confidence: "exact",
          },
          runtime: { ptyId: "pty-follow", live: true },
        }),
      ]);
      expect(mainTitle()).toBe("New dialog");
      expect(terminal() === shown).toBe(true);
    },
  );

  peekTest(
    "the main area keeps its terminal while no list names the new session, then follows in place",
    async () => {
      const previous = session({
        id: "claude:gap-s1",
        source: "claude",
        title: "First dialog",
        runtime: { ptyId: "pty-gap", live: true },
      });
      listed = [previous];
      await mountFollowing("/p-follow-gap", {
        sessionId: "claude:gap-s1",
        launchId: null,
      });
      const shown = terminal();
      expect(shown?.dataset.terminal).toBe("pty-gap");

      // After `/clear` the new session is listed only after its first prompt.
      await listAgain([{ ...previous, runtime: undefined }]);
      expect(mainTitle()).toBe("First dialog");
      expect(terminal() === shown).toBe(true);
      expect(
        document.body.textContent?.includes(
          m.sessions_terminal_finished_title(),
        ),
      ).toBe(false);

      await listAgain([
        { ...previous, runtime: undefined },
        session({
          id: "claude:gap-s2",
          source: "claude",
          title: "Second dialog",
          runtime: { ptyId: "pty-gap", live: true },
        }),
      ]);
      expect(mainTitle()).toBe("Second dialog");
      expect(terminal() === shown).toBe(true);
    },
  );

  peekTest(
    "the peek follows its terminal in place; the previous session opened later stays without it",
    async () => {
      const main = session({ id: "codex:main-other", title: "Other work" });
      const previous = session({
        id: "claude:peek-old",
        source: "claude",
        title: "Old peek dialog",
        runtime: { ptyId: "pty-peek", live: true },
      });
      listed = [main, previous];
      await mountFollowing("/p-follow-peek", {
        sessionId: "codex:main-other",
        launchId: null,
      });
      await act(async () =>
        openFollowingPeek({ sessionId: "claude:peek-old", launchId: null }),
      );
      await settle();
      expect(peekTitle()).toBe("Old peek dialog");
      const shown = terminalIn("[data-slot=sheet-content]");
      expect(shown?.dataset.terminal).toBe("pty-peek");

      const moved = [
        main,
        { ...previous, runtime: undefined },
        session({
          id: "claude:peek-new",
          source: "claude",
          title: "New peek dialog",
          runtime: { ptyId: "pty-peek", live: true },
        }),
      ];
      await listAgain(moved);
      expect(peekTitle()).toBe("New peek dialog");
      expect(terminalIn("[data-slot=sheet-content]") === shown).toBe(true);
      // The main area showed another session and stays with it.
      expect(mainTitle()).toBe("Other work");

      // The previous session, opened again, has no terminal and keeps it so.
      await act(async () =>
        openFollowingPeek({ sessionId: "claude:peek-old", launchId: null }),
      );
      await settle();
      expect(peekTitle()).toBe("Old peek dialog");
      expect(terminalIn("[data-slot=sheet-content]")).toBeNull();
      await listAgain(moved);
      expect(peekTitle()).toBe("Old peek dialog");
    },
  );

  /** The session's own content repeats no title header. */
  function expectNoContentHeader(title: string) {
    const headings = Array.from(document.querySelectorAll("h1, h2, h3"));
    expect(headings.some((heading) => heading.textContent === title)).toBe(
      false,
    );
    expect(
      document.querySelector(
        "[data-agent-session-content] header, header:not([data-main-header])",
      ),
    ).toBeNull();
  }

  function expectInOrder(elements: Element[]) {
    for (let index = 1; index < elements.length; index += 1) {
      expect(
        Boolean(
          elements[index - 1].compareDocumentPosition(elements[index]) &
          Node.DOCUMENT_POSITION_FOLLOWING,
        ),
      ).toBe(true);
    }
  }

  function menuTexts() {
    return Array.from(document.querySelectorAll("[role='menuitem']")).map(
      (item) =>
        item.querySelector("span.flex")?.firstChild?.textContent?.trim() ??
        item.textContent?.trim() ??
        "",
    );
  }

  function routineLink(
    launchId: string,
    agentSessionId: string,
    launch: Record<string, unknown>,
  ) {
    return {
      launchId,
      agentSessionId,
      launch,
      routineId: `routine-${launchId}`,
      ownerKind: "space",
      spaceId: "docs",
      ownerPath: ".",
      name: "Nightly review",
      definitionPresent: true,
    };
  }

  function terminal() {
    return document.querySelector<HTMLElement>("[data-terminal]");
  }

  function buttonByText(text: string) {
    return Array.from(document.querySelectorAll("button")).find(
      (button) => button.textContent?.trim() === text,
    ) as HTMLButtonElement | undefined;
  }

  function buttonByLabel(label: string) {
    return document.querySelector<HTMLButtonElement>(
      `button[aria-label="${label}"]`,
    )!;
  }

  function menuItem(text: string) {
    return Array.from(document.querySelectorAll("[role='menuitem']")).find(
      (item) => item.textContent?.trim() === text,
    ) as HTMLElement;
  }

  function primaryButton() {
    return document.querySelector<HTMLButtonElement>(
      "[data-external-open-primary]",
    )!;
  }

  async function openOpenWith() {
    const trigger = buttonByLabel(m.external_open_with());
    await act(async () => {
      trigger.dispatchEvent(
        new window.KeyboardEvent("keydown", {
          key: "ArrowDown",
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await settle();
  }

  function continuationItem(kind: string) {
    return (
      document.querySelector<HTMLElement>(
        `[data-session-continuation="${kind}"]`,
      ) ?? undefined
    );
  }

  /** The "Open with" menu in order: continuation entries, then the project. */
  function openWithEntries() {
    const menu = document.querySelector("[role='menu']")!;
    return Array.from(
      menu.querySelectorAll<HTMLElement>(
        "[data-session-continuation], [data-session-terminal], [data-open-with-group-separator], [data-external-app]",
      ),
    ).map(
      (entry) =>
        entry.dataset.sessionContinuation ??
        (entry.dataset.sessionTerminal
          ? `terminal:${entry.dataset.sessionTerminal}`
          : entry.dataset.externalApp
            ? `app:${entry.dataset.externalApp}`
            : "separator"),
    );
  }

  /** The primary action is disabled, and its tooltip names it and says why. */
  async function expectPrimaryUnavailable(label: string, reason: string) {
    const button = primaryButton();
    expect(button.getAttribute("aria-label")).toBe(label);
    expect(button.disabled).toBe(true);
    const wrapper = button.closest<HTMLElement>(
      "[data-external-open-primary-unavailable]",
    )!;
    await act(async () => {
      wrapper.focus();
    });
    await settle();
    const tooltip = document.querySelector("[data-slot=tooltip-content]");
    expect(tooltip?.textContent?.includes(label)).toBe(true);
    expect(tooltip?.textContent?.includes(reason)).toBe(true);
    await act(async () => {
      wrapper.blur();
    });
    await settle();
  }

  async function openMenu() {
    const trigger = buttonByLabel(m.sessions_action_more());
    await act(async () => {
      trigger.focus();
      trigger.dispatchEvent(
        new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }),
      );
    });
    await settle();
  }

  async function click(element: Element | undefined) {
    if (!element) throw new Error("element not found");
    await act(async () => {
      (element as HTMLElement).click();
    });
    await settle();
  }

  async function pressEscape(element: HTMLElement) {
    await act(async () => {
      element.focus();
      element.dispatchEvent(
        new window.KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await settle();
  }

  async function settle() {
    for (let index = 0; index < 10; index += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
    }
  }

  function session(
    overrides: Partial<ListedAgentSession> & Pick<ListedAgentSession, "id">,
  ): ListedAgentSession {
    return {
      source: "codex",
      sourceSessionId: overrides.id.replace(/^.+:/, ""),
      title: overrides.id,
      titleSource: "session-id",
      status: {
        state: "idle",
        stopReason: "end_turn",
        source: "native_status_reader",
        confidence: "approximate",
      },
      scopeKind: "project",
      scopeStatus: "ready",
      scopeConfidence: "exact",
      projectPath: "/project",
      lastActivityAt: "2026-09-29T10:00:00Z",
      resumeCommand: {
        display: "codex resume abc",
        program: "codex",
        args: ["resume", "abc"],
        cwd: "/project",
      },
      capabilities: {
        canResume: true,
        canOpenInChat: false,
      },
      ...overrides,
    };
  }

  function readSnapshot(
    session: unknown,
    writer: "none" | "acp",
    phase: "none" | "running",
  ) {
    return {
      seq: 0,
      session,
      connection: "ready",
      turn: {
        turnId: phase === "running" ? "turn-1" : null,
        phase,
        lastOutcome: null,
        status: {
          state: "idle",
          stopReason: null,
          source: "svode_runtime",
          confidence: "exact",
        },
      },
      items: [
        {
          kind: "user_message",
          segments: [],
          id: "u1",
          turnId: "replay:1",
          status: null,
          summary: replayedMessage,
          hasDetail: false,
        },
      ],
      pending: null,
      history: { source: "replay", available: true, truncatedItems: null },
      writer,
      settings: [],
      title: null,
    };
  }

  function listResult(sessions: ListedAgentSession[]) {
    return {
      generatedAt: "2026-09-29T10:00:00Z",
      projectPath: "/project",
      status: "ok",
      cache: { mode: "current" },
      sessions,
      summary: {
        returnedSessions: sessions.length,
        unresolvedCandidates: 0,
        incompleteCandidates: 0,
        malformedLines: 0,
        sourceErrors: 0,
      },
      sources: [{
        source: "codex",
        status: "ok",
        readAt: "2026-09-29T10:00:00Z",
        counts: { incompleteCandidates: 0, unresolvedCandidates: 0 },
        diagnostics: [],
      }],
    };
  }
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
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
      constructor(private readonly callback: ResizeObserverCallback) {}
      disconnect() {}
      observe(node: Element) {
        if (node.hasAttribute("data-child-badges")) {
          const width = node.closest('[role="dialog"]') ? 240 : 820;
          this.callback(
            [{ contentRect: { width } } as ResizeObserverEntry],
            this as unknown as ResizeObserver,
          );
        }
      }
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
