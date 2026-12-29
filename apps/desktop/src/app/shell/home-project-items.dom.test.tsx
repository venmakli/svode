import * as bunTest from "bun:test";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

if (process.env.SVODE_HOME_PROJECT_ITEMS_DOM !== "1") {
  test("Home project items DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_HOME_PROJECT_ITEMS_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const { mock } = bunTest;
  const dom = new JSDOM("<!doctype html><div id='app'></div>", {
    url: "http://localhost/",
    pretendToBeVisual: true,
  });
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    localStorage: dom.window.localStorage,
    HTMLElement: dom.window.HTMLElement,
    Element: dom.window.Element,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    Event: dom.window.Event,
    CustomEvent: dom.window.CustomEvent,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    PointerEvent: dom.window.MouseEvent,
    FocusEvent: dom.window.FocusEvent,
    DocumentFragment: dom.window.DocumentFragment,
    MutationObserver: dom.window.MutationObserver,
    ResizeObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
    },
    DOMRect: dom.window.DOMRect,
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
  Object.defineProperty(dom.window, "matchMedia", {
    value: () => ({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    }),
  });

  type Item = { key: Record<string, string>; title: string };
  interface ProjectData {
    pinned: Item[];
    kept: Item[];
    sessions: unknown[];
  }
  const page = (path: string): Item => ({
    key: { kind: "page", path },
    title: path,
  });
  const running = (id: string, title: string) => ({
    id,
    source: "codex",
    sourceSessionId: id,
    title,
    titleSource: "cli-title",
    status: {
      state: "running",
      source: "native_status_reader",
      confidence: "approximate",
    },
    scopeKind: "project",
    scopeStatus: "ready",
    scopeConfidence: "exact",
    lastActivityAt: "2026-10-06T10:00:00Z",
    capabilities: { canResume: false, canOpenInChat: true },
  });
  let data: Record<string, ProjectData> = {};
  let navigationHeld = Promise.resolve();
  let spacesHeld = Promise.resolve();
  let partial = false;
  let denied = false;
  let sessionsDenied = false;
  let spacesError: unknown;
  let guardHeld = Promise.resolve();
  let unkeepHeld = Promise.resolve();
  let admission: string | null = null;
  let failReads = false;
  let failSessions = false;
  /** A session read in flight until it is released. */
  let sessionsHeld: Promise<void> = Promise.resolve();
  const commands: [string, Record<string, unknown>][] = [];
  const stateOf = (path: string) => ({
    pinned: data[path].pinned,
    kept: data[path].kept,
  });
  const { mockNativeIpc, emitNativeTestEvent } =
    await import("@/platform/native/testing");
  mockNativeIpc(
    async (command, input) => {
      const args = (input ?? {}) as Record<string, unknown>;
      commands.push([command, args]);
      const path = args.projectPath as string;
      switch (command) {
        case "linked_project_copies": {
          const address = {
            machineId: "fixture-machine",
            projectId: "credentials",
          };
          return {
            localMachineId: "fixture-machine",
            groups: admission
              ? [
                  {
                    id: "group",
                    home: address,
                    members: [address],
                    admissions: [{ address, token: admission }],
                  },
                ]
              : [],
          };
        }
        case "navigation_read":
          if (denied) throw { class: "address_denied" };
          if (failReads) throw new Error("unreadable");
          {
            const result = stateOf(path);
            await navigationHeld;
            return result;
          }
        case "navigation_unkeep":
          await unkeepHeld;
          data[path].kept = data[path].kept.filter(
            (item) =>
              !(args.keys as Item["key"][]).some(
                (key) => key.path === item.key.path,
              ),
          );
          return stateOf(path);
        case "navigation_keep": {
          const item = args.item as Item;
          const before = args.before as Item["key"] | null;
          const at = before
            ? data[path].kept.findIndex(
                (kept) => JSON.stringify(kept.key) === JSON.stringify(before),
              )
            : -1;
          data[path].kept =
            at < 0
              ? [...data[path].kept, item]
              : [
                  ...data[path].kept.slice(0, at),
                  item,
                  ...data[path].kept.slice(at),
                ];
          return stateOf(path);
        }
        case "navigation_pin": {
          const item = args.item as Item;
          data[path].kept = data[path].kept.filter(
            (kept) => kept.key.path !== item.key.path,
          );
          data[path].pinned = [...data[path].pinned, item];
          return stateOf(path);
        }
        case "agent_sessions_list":
        case "agent_sessions_list_saved":
          if (sessionsDenied) throw { class: "address_denied" };
          if (failReads || failSessions) throw new Error("unreadable");
          await sessionsHeld;
          return {
            status: partial ? "partial" : "ok",
            generatedAt: "",
            projectPath: path,
            sessions: data[path].sessions,
            sources: [],
            summary: {},
            cache: { mode: "current" },
          };
        case "list_spaces":
          await spacesHeld;
          if (spacesError) throw spacesError;
          return [];
        default:
          return [];
      }
    },
    { shouldMockEvents: true },
  );

  const project = (id: string, status: "ready" | "missing" = "ready") => ({
    id,
    name: id.toUpperCase(),
    icon: "",
    description: "",
    path: `/projects/${id}`,
    hasSpaces: false,
    hasSchema: false,
    lastOpened: null,
    status,
    lfsState: "n/a" as const,
  });
  const spaceState = {
    rootSpaces: [project("active")],
    activeRootId: "active" as string | null,
    activeRootPath: "/projects/active" as string | null,
    activeSpaceId: null,
    spaces: [],
    openSpace: async () => {},
    clearActiveSpace() {},
  };
  let allow = true;
  let destination: string | undefined;
  let selected: string | undefined;
  let otherWindows: string[] = [];
  const calls = {
    guard: 0,
    activate: [] as [string, unknown][],
    opened: [] as string[],
    sessions: [] as string[],
  };
  const space = { ...(await import("@/features/space")) };
  mock.module("@/features/space", () => ({
    ...space,
    useSpace: (selector?: (value: typeof spaceState) => unknown) =>
      selector ? selector(spaceState) : spaceState,
    getSpaceSnapshot: () =>
      selected
        ? {
            ...spaceState,
            activeRootId: selected,
            activeRootPath: project(selected).path,
          }
        : spaceState,
    useSpaceActions: () => ({
      activateHomeRoot: async (id: string, request: unknown) => {
        calls.activate.push([id, request]);
        if (otherWindows.includes(id)) return "otherWindow";
        selected = destination ?? id;
        return "opened";
      },
    }),
  }));
  mock.module("./navigation-guards", () => ({
    passNavigationGuards: async () => {
      calls.guard++;
      await guardHeld;
      return allow;
    },
  }));
  const items = { ...(await import("./navigation-sidebar-items")) };
  mock.module("./navigation-sidebar-items", () => ({
    ...items,
    useOpenNavigationArtifact:
      ({
        onBeforeNavigation,
      }: {
        onBeforeNavigation: () => Promise<boolean>;
      }) =>
      async (item: Item) => {
        if (await onBeforeNavigation()) calls.opened.push(item.title);
      },
  }));
  const peekHost = { ...(await import("./agent-session-peek-host")) };
  mock.module("./agent-session-peek-host", () => ({
    ...peekHost,
    useOpenSessionInMainArea:
      () =>
      async (
        target: { sessionId: string },
        _session: unknown,
        options: { focus?: string; guarded?: boolean },
      ) => {
        // A row of the sidebar asks for focus in the chat's composer.
        if (options.guarded && options.focus === "composer") {
          calls.sessions.push(target.sessionId);
        }
        return true;
      },
  }));

  const { SidebarProvider } = await import("@/components/ui/sidebar");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  let temporary: string | undefined;
  mock.module("./main-area-object", () => ({
    useMainAreaObject: () =>
      temporary ? { kind: "item", item: page(temporary), shown: true } : null,
  }));
  const { HomeProjectItems } = await import("./home-project-items");
  const m = await import("@/paraglide/messages.js");
  const root = createRoot(document.getElementById("app")!);
  const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

  type Availability = "available" | "otherWindow" | "missing" | "broken";
  const { useHomeProjectScopes } = await import("@/features/home");
  function List({
    id,
    availability,
  }: {
    id: string | null;
    availability: Availability;
  }) {
    const scopes = useHomeProjectScopes();
    return id ? (
      <HomeProjectItems
        scope={scopes.get(id)}
        project={spaceState.rootSpaces.find((root) => root.id === id)!}
        availability={availability}
        onActivateContent={() => {}}
        onBeforeNavigation={async () => true}
      />
    ) : null;
  }

  async function render(
    id: string,
    availability: Availability = "available",
    status: "ready" | "missing" = "ready",
  ) {
    await act(async () => root.render(null));
    spaceState.rootSpaces = [project("active"), project(id, status)];
    await show(id, availability);
  }
  async function show(id: string, availability: Availability) {
    await act(async () =>
      root.render(
        <TooltipProvider delayDuration={0}>
          <SidebarProvider>
            <ul>
              <List id={id} availability={availability} />
            </ul>
          </SidebarProvider>
        </TooltipProvider>,
      ),
    );
    await act(settle);
  }
  const rows = () =>
    [
      ...document.querySelectorAll<HTMLButtonElement>(
        "[data-sidebar=menu-button]",
      ),
    ].map((button) => button.textContent ?? "");
  const row = (title: string) =>
    [
      ...document.querySelectorAll<HTMLButtonElement>(
        "[data-sidebar=menu-button]",
      ),
    ].find((button) => button.textContent?.startsWith(title))!;
  const text = () => document.body.textContent ?? "";
  function reset(next: Record<string, ProjectData>) {
    data = next;
    failReads = false;
    partial = denied = false;
    spacesError = undefined;
    guardHeld = Promise.resolve();
    admission = null;
    navigationHeld = sessionsHeld = spacesHeld = unkeepHeld = Promise.resolve();
    failSessions = false;
    allow = true;
    selected = destination = undefined;
    otherWindows = [];
    calls.guard = 0;
    calls.activate = [];
    calls.opened = [];
    calls.sessions = [];
    commands.length = 0;
  }
  const notes = () => ({
    pinned: [page("roadmap.md")],
    kept: [
      page("plan.md"),
      { key: { kind: "session", sessionId: "codex:w" }, title: "Work" },
    ],
    sessions: [running("codex:w", "Work")],
  });

  test("an inactive project lists its pins, then its Now in one list, each once", async () => {
    reset({ "/projects/notes": notes() });
    await render("notes");
    // A pinned row names its pin; the mark shows in the badge slot. A kept
    // session that works stays where it is kept (DF-206 R1).
    expect(rows()).toEqual([
      `roadmap.md${m.navigation_pinned_item()}`,
      "plan.md",
      `Work${m.sessions_status_running()}`,
    ]);
    // The project is read apart from its runtime: no full catalog read.
    const names = commands.map(([command]) => command);
    expect(names.includes("navigation_read")).toBe(true);
    expect(names.includes("agent_sessions_list_saved")).toBe(true);
    expect(names.includes("agent_sessions_list")).toBe(false);
    expect(names.includes("agent_sessions_refresh")).toBe(false);
  });

  test("an object opens after the guard by activating its project", async () => {
    reset({ "/projects/notes": notes() });
    await render("notes");
    allow = false;
    await act(async () => row("plan.md").click());
    await act(settle);
    expect(calls.activate).toEqual([]);
    expect(calls.opened).toEqual([]);

    allow = true;
    await act(async () => row("plan.md").click());
    await act(settle);
    expect(calls.activate).toEqual([
      ["notes", { kind: "open", item: page("plan.md") }],
    ]);
    expect(calls.opened).toEqual(["plan.md"]);
    // The guard passed once: the opening does not ask again.
    expect(calls.guard).toBe(2);

    await act(async () => row("Work").click());
    await act(settle);
    expect(calls.sessions).toEqual(["codex:w"]);
  });

  test("an object of a project in another window opens there, past this guard", async () => {
    reset({ "/projects/notes": notes() });
    otherWindows = ["notes"];
    await render("notes", "otherWindow");
    await act(async () => row("plan.md").click());
    await act(settle);
    expect(calls.guard).toBe(0);
    expect(calls.activate).toEqual([
      ["notes", { kind: "open", item: page("plan.md") }],
    ]);
    expect(calls.opened).toEqual([]);
  });

  test("a change of destination while activating never opens the object in a different copy", async () => {
    reset({ "/projects/notes": notes() });
    await render("notes");
    destination = "elsewhere";
    await act(async () => row("plan.md").click());
    expect(calls.opened).toEqual([]);
  });

  test("a pending guard cannot activate a project handed off to another window", async () => {
    reset({ "/projects/guard": notes() });
    await render("guard");
    const guard = Promise.withResolvers<void>();
    guardHeld = guard.promise;
    await act(async () => row("plan.md").click());
    await show("guard", "otherWindow");
    await act(async () => guard.resolve());
    expect(calls.activate).toEqual([]);
  });

  test("a missing caption is nonblocking, but explicit access refusal clears rows", async () => {
    reset({ "/projects/captions": notes() });
    spacesError = new Error("busy");
    await render("captions");
    expect(rows()).toHaveLength(3);
    spacesError = { class: "address_denied" };
    await render("captions");
    expect(rows()).toEqual([]);
    expect(text()).toContain(m.app_retry());
  });

  test("menu actions change the project's own navigation state", async () => {
    reset({ "/projects/notes": notes() });
    await render("notes");
    const close = document.querySelector<HTMLButtonElement>(
      `[aria-label='${m.navigation_close_item({ title: "plan.md" })}']`,
    )!;
    await act(async () => close.click());
    await act(settle);
    expect(rows().some((title) => title.startsWith("plan.md"))).toBe(false);
    expect(
      commands.find(([command]) => command === "navigation_unkeep")?.[1]
        .projectPath,
    ).toBe("/projects/notes");
  });

  test("an active session of an inactive project closes from Now and keeps working (DF-207 R1, R2)", async () => {
    reset({
      "/projects/hiding": {
        ...notes(),
        sessions: [running("codex:w", "Work"), running("codex:x", "Extra")],
      },
    });
    await render("hiding");
    expect(rows()).toEqual([
      `roadmap.md${m.navigation_pinned_item()}`,
      "plan.md",
      `Work${m.sessions_status_running()}`,
      `Extra${m.sessions_status_running()}`,
    ]);
    const closeOf = (title: string) =>
      document.querySelector<HTMLButtonElement>(
        `[aria-label='${m.navigation_close_item({ title })}']`,
      )!;
    // The close button of a working session tells it keeps working.
    const extra = closeOf("Extra");
    expect(extra.dataset.state).toBe("closed");
    expect(closeOf("plan.md").dataset.state).toBe(undefined);
    await act(async () => extra.focus());
    await act(settle);
    expect(text().includes(m.navigation_close_keeps_working())).toBe(true);

    commands.length = 0;
    await act(async () => extra.click());
    await act(async () => closeOf("Work").click());
    await act(settle);
    expect(rows()).toEqual([
      `roadmap.md${m.navigation_pinned_item()}`,
      "plan.md",
    ]);
    // Only the kept one is unkept; nothing else is asked of Desktop.
    expect(commands.map(([command]) => command)).toEqual(["navigation_unkeep"]);
    expect(commands[0][1].keys).toEqual([
      { kind: "session", sessionId: "codex:w" },
    ]);

    // Read again, they stay hidden while nothing new happens.
    await render("hiding");
    expect(rows()).toEqual([
      `roadmap.md${m.navigation_pinned_item()}`,
      "plan.md",
    ]);
  });

  test("a project's hidden rows and order of Now survive its rows mounting again before its sessions are read (DF-207 R4, DF-206 R6)", async () => {
    const early = {
      ...running("codex:e", "Early"),
      lastActivityAt: "2026-10-06T09:00:00Z",
    };
    reset({
      "/projects/remount": {
        pinned: [],
        kept: [page("plan.md")],
        sessions: [running("codex:l", "Late")],
      },
    });
    await render("remount");
    // A session that came later, though active earlier, comes last.
    data["/projects/remount"].sessions = [
      running("codex:l", "Late"),
      early,
      running("codex:h", "Hidden"),
    ];
    await act(async () => window.dispatchEvent(new window.Event("focus")));
    await act(settle);
    expect(rows()).toEqual([
      "plan.md",
      `Late${m.sessions_status_running()}`,
      `Early${m.sessions_status_running()}`,
      `Hidden${m.sessions_status_running()}`,
    ]);
    await act(async () =>
      document
        .querySelector<HTMLButtonElement>(
          `[aria-label='${m.navigation_close_item({ title: "Hidden" })}']`,
        )!
        .click(),
    );
    await act(settle);

    // The rows mount again, as when the project becomes inactive, and its
    // sessions are read only after its navigation state.
    let release = () => {};
    sessionsHeld = new Promise((resolve) => {
      release = resolve;
    });
    await render("remount");
    release();
    sessionsHeld = Promise.resolve();
    await act(settle);
    expect(rows()).toEqual([
      "plan.md",
      `Late${m.sessions_status_running()}`,
      `Early${m.sessions_status_running()}`,
    ]);
  });

  test("a session of an inactive project that ends stays kept in its place; a closed one does not (DF-210 R1, R2)", async () => {
    const ended = (id: string, title: string) => ({
      ...running(id, title),
      status: {
        state: "idle",
        stopReason: "end_turn",
        source: "native_status_reader",
        confidence: "approximate",
      },
    });
    reset({
      "/projects/ending": {
        pinned: [],
        kept: [page("plan.md")],
        sessions: [running("codex:w", "Work"), running("codex:x", "Extra")],
      },
    });
    await render("ending");
    // An object kept from the tree comes after the active sessions.
    data["/projects/ending"].kept = [page("plan.md"), page("below.md")];
    const readAgain = async () => {
      await act(async () => window.dispatchEvent(new window.Event("focus")));
      await act(settle);
    };
    await readAgain();
    expect(rows()).toEqual([
      "plan.md",
      `Work${m.sessions_status_running()}`,
      `Extra${m.sessions_status_running()}`,
      "below.md",
    ]);
    await act(async () =>
      document
        .querySelector<HTMLButtonElement>(
          `[aria-label='${m.navigation_close_item({ title: "Extra" })}']`,
        )!
        .click(),
    );
    await act(settle);

    commands.length = 0;
    data["/projects/ending"].sessions = [
      ended("codex:w", "Work"),
      ended("codex:x", "Extra"),
    ];
    await readAgain();
    const keeps = commands.filter(([command]) => command === "navigation_keep");
    expect(keeps.map(([, args]) => [args.item, args.before])).toEqual([
      [
        { key: { kind: "session", sessionId: "codex:w" }, title: "Work" },
        page("below.md").key,
      ],
    ]);
    expect(rows()).toEqual([
      "plan.md",
      `Work${m.sessions_status_done()}`,
      "below.md",
    ]);
    expect(data["/projects/ending"].kept.map((item) => item.title)).toEqual([
      "plan.md",
      "Work",
      "below.md",
    ]);
  });

  test("an empty project says so in a muted row", async () => {
    reset({ "/projects/empty": { pinned: [], kept: [], sessions: [] } });
    await render("empty");
    expect(rows()).toEqual([]);
    expect(text().includes(m.home_project_items_empty())).toBe(true);
  });

  test("reopen keeps the same DOM through either order of replies, without reads while collapsed", async () => {
    reset({ "/projects/hold": notes() });
    await render("hold");
    const before = rows();
    for (const navigationFirst of [true, false]) {
      await act(async () => root.render(null));
      commands.length = 0;
      await act(async () => window.dispatchEvent(new window.Event("focus")));
      expect(commands).toEqual([]);
      const nav = Promise.withResolvers<void>();
      const list = Promise.withResolvers<void>();
      navigationHeld = nav.promise;
      sessionsHeld = list.promise;
      await render("hold");
      const first = row("roadmap.md");
      expect(rows()).toEqual(before);
      expect(document.querySelector("[data-slot=skeleton]")).toBeNull();
      expect(
        document.querySelector(
          `[aria-label='${m.navigation_unpin_item({ title: "roadmap.md" })}']`,
        ),
      ).not.toBeNull();
      await act(async () => row("plan.md").click());
      expect(calls.opened.at(-1)).toBe("plan.md");
      await act(async () => (navigationFirst ? nav : list).resolve());
      expect(rows()).toEqual(before);
      expect(row("roadmap.md")).toBe(first);
      await act(async () => (navigationFirst ? list : nav).resolve());
      expect(rows()).toEqual(before);
      expect(row("roadmap.md")).toBe(first);
    }
  });

  test("a close settles once through remount, and an older read cannot restore it", async () => {
    reset({ "/projects/write": notes() });
    await render("write");
    const nav = Promise.withResolvers<void>();
    navigationHeld = nav.promise;
    await render("write");
    const close = () =>
      document
        .querySelector<HTMLButtonElement>(
          `[aria-label='${m.navigation_close_item({ title: "plan.md" })}']`,
        )!
        .click();
    const write = Promise.withResolvers<void>();
    unkeepHeld = write.promise;
    await act(async () => close());
    await render("write");
    await act(async () => close());
    expect(
      commands.filter(([name]) => name === "navigation_unkeep"),
    ).toHaveLength(1);
    await act(async () => write.resolve());
    await act(async () => nav.resolve());
    expect(row("plan.md")).toBeUndefined();
  });

  test("empty is ready, an error retains it, and first load with no data can retry", async () => {
    reset({ "/projects/none": { pinned: [], kept: [], sessions: [] } });
    const held = Promise.withResolvers<void>();
    navigationHeld = held.promise;
    await render("none");
    expect(document.querySelector("[data-slot=skeleton]")).not.toBeNull();
    await act(async () => held.resolve());
    expect(text()).toContain(m.home_project_items_empty());
    failReads = true;
    await render("none");
    expect(text()).toContain(m.home_project_items_empty());
    expect(text()).toContain(m.app_retry());
    failReads = false;
    data["/projects/none"] = notes();
    await act(async () =>
      [...document.querySelectorAll("button")]
        .find((button) => button.textContent === m.app_retry())!
        .click(),
    );
    expect(rows()).toHaveLength(3);
  });

  test("unread sources retain unavailable rows until a complete list", async () => {
    reset({
      "/projects/part": {
        pinned: [],
        kept: [],
        sessions: [running("codex:active", "Activity")],
      },
    });
    await render("part");
    partial = true;
    data["/projects/part"].sessions = [];
    await render("part");
    expect(row("Activity")).toBeDefined();
    expect(text()).toContain(m.app_retry());
    await act(async () => row("Activity").click());
    expect(calls.activate).toEqual([]);
    partial = false;
    await render("part");
    expect(rows()).toEqual([]);
  });

  test("access refusal evicts the projection and late reads cannot outlive a registration", async () => {
    reset({ "/projects/revoked": notes() });
    await render("revoked");
    denied = true;
    await render("revoked");
    expect(rows()).toEqual([]);
    expect(text()).toContain(m.app_retry());
    denied = false;
    const nav = Promise.withResolvers<void>();
    navigationHeld = nav.promise;
    await render("revoked");
    expect(rows()).toEqual([]);
    await act(async () => nav.resolve());
    expect(rows()).toHaveLength(3);
    const late = Promise.withResolvers<void>();
    navigationHeld = late.promise;
    await render("revoked");
    spaceState.rootSpaces = [project("active")];
    await act(async () =>
      root.render(<List id={null} availability="available" />),
    );
    await act(async () => late.resolve());
    const newRead = Promise.withResolvers<void>();
    navigationHeld = newRead.promise;
    data["/projects/revoked"] = { pinned: [], kept: [], sessions: [] };
    await render("revoked");
    expect(rows()).toEqual([]);
    await act(async () => newRead.resolve());
    expect(text()).toContain(m.home_project_items_empty());
  });

  test("rotating an admission discards the previous group projection", async () => {
    reset({ "/projects/credentials": notes() });
    admission = "first";
    await render("credentials");
    expect(rows()).toHaveLength(3);
    const gate = Promise.withResolvers<void>();
    navigationHeld = gate.promise;
    admission = "replacement";
    await act(async () => window.dispatchEvent(new window.Event("focus")));
    await act(settle);
    expect(rows()).toEqual([]);
    await act(async () => gate.resolve());
    expect(rows()).toHaveLength(3);
  });

  test("a failed read offers Retry", async () => {
    reset({ "/projects/notes": notes() });
    failReads = true;
    await render("notes");
    expect(text().includes(m.home_project_items_failed())).toBe(true);
    failReads = false;
    partial = denied = false;
    spacesError = undefined;
    guardHeld = Promise.resolve();
    admission = null;
    navigationHeld = sessionsHeld = spacesHeld = unkeepHeld = Promise.resolve();
    const retry = [...document.querySelectorAll("button")].find(
      (button) => button.textContent === m.app_retry(),
    )!;
    await act(async () => retry.click());
    await act(settle);
    expect(text().includes(m.home_project_items_failed())).toBe(false);
    expect(rows().length).toBe(3);
  });

  test("a failed session read offers Retry once the navigation is read", async () => {
    reset({ "/projects/notes": notes() });
    failSessions = true;
    await render("notes");
    expect(text().includes(m.home_project_items_failed())).toBe(true);
    failSessions = false;
    const retry = [...document.querySelectorAll("button")].find(
      (button) => button.textContent === m.app_retry(),
    )!;
    await act(async () => retry.click());
    await act(settle);
    expect(rows().length).toBe(3);
  });

  test("an unavailable project shows why and reads nothing", async () => {
    reset({});
    await render("gone", "missing", "missing");
    expect(text().includes(m.home_project_missing())).toBe(true);
    expect(
      commands.filter(([command]) => command !== "linked_project_copies"),
    ).toEqual([]);
  });

  const { useNavigationStateLifecycle } = await import("@/features/navigation");
  const { useAgentSessionCatalogLifecycle } =
    await import("@/features/agent-sessions");
  const { NowOrderTracker } = await import("./now-rows");

  function Home({ visible }: { visible: boolean }) {
    const scopes = useHomeProjectScopes();
    const scope = scopes.get(spaceState.activeRootId!);
    useNavigationStateLifecycle(spaceState.activeRootPath, "", scope);
    useAgentSessionCatalogLifecycle(spaceState.activeRootPath);
    return (
      <>
        <NowOrderTracker scope={scope} />
        {visible &&
          spaceState.rootSpaces.map((project) => (
            <ul key={project.id}>
              <HomeProjectItems
                project={project}
                availability="available"
                scope={scopes.get(project.id)}
                onActivateContent={() => {}}
                onBeforeNavigation={async () => {
                  await guardHeld;
                  return allow;
                }}
              />
            </ul>
          ))}
      </>
    );
  }

  async function visit(id: string, visible = true) {
    spaceState.activeRootId = id;
    spaceState.activeRootPath = project(id).path;
    await act(async () =>
      root.render(
        <TooltipProvider delayDuration={0}>
          <SidebarProvider>
            <Home visible={visible} />
          </SidebarProvider>
        </TooltipProvider>,
      ),
    );
    await act(settle);
  }

  async function startHome() {
    await act(async () => root.render(null));
    spaceState.rootSpaces = ["a", "b", "c"].map((id) => project(id));
    reset({
      "/projects/a": {
        pinned: [page("A.md")],
        kept: [],
        sessions: [running("codex:a", "A chat")],
      },
      "/projects/b": {
        pinned: [page("B.md"), page("B2.md")],
        kept: [page("B3.md")],
        sessions: [running("codex:b", "B chat")],
      },
      "/projects/c": { pinned: [], kept: [], sessions: [] },
    });
    await visit("a");
  }

  function reads(id: string) {
    const names = commands
      .filter(
        ([, args]) =>
          (args.projectPath ?? args.spacePath) === `/projects/${id}`,
      )
      .map(([name]) => name);
    return {
      navigation: names.filter((name) => name === "navigation_read").length,
      sessions: names.filter((name) => name === "agent_sessions_list_saved")
        .length,
      spaces: names.filter((name) => name === "list_spaces").length,
      active: names.filter((name) => name === "agent_sessions_list").length,
    };
  }

  test("active binding reads once and changing A or its role does not restart C", async () => {
    await startHome();
    expect(reads("a").navigation).toBe(1);
    const initial = { navigation: 1, sessions: 1, spaces: 1, active: 0 };
    expect(reads("c")).toEqual(initial);
    data["/projects/a"].pinned = [page("changed.md")];
    await act(() =>
      emitNativeTestEvent("navigation:changed", { projectPath: "/projects/a" }),
    );
    expect(row("changed.md")).toBeDefined();
    expect(reads("a").navigation).toBe(2);
    await visit("b");
    await visit("a");
    expect(reads("c")).toEqual(initial);
    expect(reads("a").navigation).toBe(4);
  });

  test("coincident retry, interval, visibility and focus share each pending read", async () => {
    const id = "signals";
    reset({ "/projects/signals": notes() });
    const interval = window.setInterval;
    const clear = window.clearInterval;
    let tick: (() => void) | undefined;
    window.setInterval = ((fn: TimerHandler, delay?: number) => {
      if (delay === 15000 && typeof fn === "function") {
        tick = () => fn();
        return 432;
      }
      return Reflect.apply(interval, window, [fn, delay]);
    }) as typeof interval;
    window.clearInterval = (handle) => {
      if (handle === 432) tick = undefined;
      else Reflect.apply(clear, window, [handle]);
    };
    try {
      failSessions = true;
      await render(id);
      failSessions = false;
      commands.length = 0;
      const pending = Promise.withResolvers<void>();
      navigationHeld = sessionsHeld = spacesHeld = pending.promise;
      const retry = [...document.querySelectorAll("button")].find(
        (button) => button.textContent === m.app_retry(),
      )!;
      expect(tick).toBeDefined();
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value: "hidden",
      });
      try {
        await act(async () => tick!());
        expect(commands).toHaveLength(0);
      } finally {
        Reflect.deleteProperty(document, "visibilityState");
      }
      await act(async () => {
        tick!();
        retry.click();
        document.dispatchEvent(new window.Event("visibilitychange"));
        window.dispatchEvent(new window.Event("focus"));
      });
      expect(reads(id)).toEqual({
        navigation: 1,
        sessions: 1,
        spaces: 1,
        active: 0,
      });
      await act(async () => pending.resolve());
      expect(rows()).toHaveLength(3);
      expect(reads(id)).toEqual({
        navigation: 1,
        sessions: 1,
        spaces: 1,
        active: 0,
      });
      await act(async () => root.render(null));
      expect(tick).toBeUndefined();
    } finally {
      window.setInterval = interval;
      window.clearInterval = clear;
    }
  });

  test("a change during a poll causes one fresh read, scoped to the addressed source", async () => {
    await startHome();
    commands.length = 0;
    const held = Promise.withResolvers<void>();
    navigationHeld = sessionsHeld = spacesHeld = held.promise;
    await act(async () => window.dispatchEvent(new window.Event("focus")));
    const path = "/projects/b";
    data[path].pinned = [page("from-other-window.md")];
    await act(async () => {
      await emitNativeTestEvent("navigation:changed", { projectPath: path });
      await emitNativeTestEvent("navigation:changed", { projectPath: path });
      await emitNativeTestEvent("runtime:refresh", {
        projectPath: "/projects/c",
        spaces: [],
      });
    });
    const initial = { navigation: 1, sessions: 1, spaces: 1, active: 0 };
    expect(reads("b")).toEqual(initial);
    expect(reads("c")).toEqual(initial);
    await act(async () => held.resolve());
    expect(reads("b")).toEqual({ ...initial, navigation: 2 });
    expect(row("from-other-window.md")).toBeDefined();
    expect(reads("c")).toEqual({
      navigation: 2,
      sessions: 2,
      spaces: 2,
      active: 0,
    });
  });

  test("switching roles inside Home and through a Space keeps pins, Now and an empty neighbour through both reply orders", async () => {
    await startHome();
    const pin = m.navigation_pinned_item();
    const before = [
      "A.md" + pin,
      "A chat" + m.sessions_status_running(),
      "B.md" + pin,
      "B2.md" + pin,
      "B3.md",
      "B chat" + m.sessions_status_running(),
    ];
    expect(rows()).toEqual(before);
    for (const space of [false, true]) {
      for (const next of ["b", "a"]) {
        const nav = Promise.withResolvers<void>();
        const list = Promise.withResolvers<void>();
        navigationHeld = nav.promise;
        sessionsHeld = list.promise;
        if (space) await visit(next, false);
        await visit(next);
        const check = () => {
          expect(rows()).toEqual(before);
          expect(document.querySelector("[data-slot=skeleton]")).toBeNull();
          expect(text()).toContain(m.home_project_items_empty());
        };
        check();
        const node = row("B.md");
        expect(
          document.querySelector(
            '[aria-label="' + m.navigation_unpin_item({ title: "B.md" }) + '"]',
          ),
        ).not.toBeNull();
        await act(async () => (next === "b" ? list : nav).resolve());
        check();
        await act(async () => (next === "b" ? nav : list).resolve());
        await act(settle);
        check();
        expect(row("B.md")).toBe(node);
      }
    }
    expect(
      commands.filter(([name]) =>
        ["navigation_keep", "navigation_pin", "navigation_unkeep"].includes(
          name,
        ),
      ),
    ).toEqual([]);
  });

  test("Space updates win on return, and a temporary row belongs only to the current display", async () => {
    await startHome();
    temporary = "Temporary.md";
    await visit("a");
    expect(row("Temporary.md")).toBeDefined();
    temporary = undefined;
    await visit("b", false);
    data["/projects/b"].kept = [page("changed.md")];
    await act(async () => window.dispatchEvent(new window.Event("focus")));
    await act(settle);
    const nav = Promise.withResolvers<void>();
    navigationHeld = nav.promise;
    await visit("a");
    expect(rows()).toContain("changed.md");
    expect(rows()).not.toContain("B3.md");
    expect(row("Temporary.md")).toBeUndefined();
    await act(async () => nav.resolve());
  });

  test("closing a displayed kept row targets the newly active owner before either read and cannot be undone by an old response", async () => {
    await startHome();
    const nav = Promise.withResolvers<void>();
    navigationHeld = sessionsHeld = nav.promise;
    await visit("b");
    await act(async () =>
      document
        .querySelector<HTMLButtonElement>(
          '[aria-label="' + m.navigation_close_item({ title: "B3.md" }) + '"]',
        )!
        .click(),
    );
    expect(rows()).not.toContain("B3.md");
    await act(async () => nav.resolve());
    expect(rows()).not.toContain("B3.md");
    expect(
      commands
        .filter(([name]) => name === "navigation_unkeep")
        .map(([, args]) => args.projectPath),
    ).toEqual(["/projects/b"]);
    await act(async () => root.render(null));
  });

  test("a pending close of an inactive row is still pending after activation", async () => {
    await startHome();
    const write = Promise.withResolvers<void>();
    unkeepHeld = write.promise;
    const close = () =>
      document
        .querySelector<HTMLButtonElement>(
          '[aria-label="' + m.navigation_close_item({ title: "B3.md" }) + '"]',
        )!
        .click();
    await act(async () => close());
    await visit("b");
    await act(async () => close());
    expect(
      commands.filter(([name]) => name === "navigation_unkeep"),
    ).toHaveLength(1);
    await act(async () => write.resolve());
    await act(settle);
    expect(row("B3.md")).toBeUndefined();
  });

  test("a guard from an old active role cannot open a row after leaving and returning", async () => {
    await startHome();
    const guard = Promise.withResolvers<void>();
    guardHeld = guard.promise;
    await act(async () => row("A.md").click());
    await visit("b");
    await visit("a");
    await act(async () => guard.resolve());
    expect(calls.opened).toEqual([]);
  });

  test("an active access refusal evicts old Home data until a successful retry", async () => {
    await startHome();
    sessionsDenied = true;
    await visit("b");
    expect(row("B.md")).toBeUndefined();
    expect(text()).toContain(m.app_retry());
    sessionsDenied = false;
    const retry = [
      ...document.querySelectorAll("ul:nth-of-type(2) button"),
    ].find(
      (button) => button.textContent === m.app_retry(),
    ) as HTMLButtonElement;
    await act(async () => retry.click());
    await act(settle);
    expect(row("B.md")).toBeDefined();
    await act(async () => root.render(null));
  });
}
