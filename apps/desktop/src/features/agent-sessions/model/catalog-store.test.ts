import { expect, test } from "bun:test";
import { createAgentSessionCatalogStore } from "./catalog-store";
import { agentSessionTerminalFollow } from "./terminal-follow";
import type { AgentSessionScopeGroup } from "./types";
import {
  fakeCatalogApi,
  flushPromises,
  listResult,
  listedSession,
} from "./testing/catalog";

const rootScope: AgentSessionScopeGroup = {
  id: "project:/project",
  kind: "project",
  scopeId: "root",
  name: "Project",
  icon: null,
  path: "/project",
  status: "ready",
};

test("catalog coalesces concurrent full-list loads of one project", async () => {
  const api = fakeCatalogApi();
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");

  await Promise.all([
    store.getState().load(),
    store.getState().load(),
    store.getState().load({ force: true }),
  ]);

  expect(api.calls).toEqual(["list:/project"]);
  expect(store.getState().listedAt === null).toBe(false);
});

test("restored connection replaces an interrupted list once without activating linked copies", async () => {
  const api = fakeCatalogApi();
  const held = Promise.withResolvers<void>();
  const calls: string[] = [];
  api.list = async (project) => {
    const id = calls.length === 0 ? "old" : "new";
    calls.push(project);
    await held.promise;
    return listResult([listedSession({ id })]);
  };
  const store = createAgentSessionCatalogStore(api);
  const seen = new Set<string>();
  store.subscribe((state) => state.sessions.forEach((row) => seen.add(row.id)));
  store.getState().setProject("/project");
  const first = store.getState().load();
  const restored = store.getState().load({ afterReconnect: true });
  const duplicate = store.getState().load({ afterReconnect: true });
  expect(calls).toEqual(["/project"]);
  held.resolve();
  await Promise.all([first, restored, duplicate]);
  expect(calls).toEqual(["/project", "/project"]);
  expect([...seen]).toEqual(["new"]);
  expect(api.calls).toEqual([]);
});

const routineTarget = {
  sessionId: "codex:completed-routine",
  launchId: "launch-routine",
  routine: {
    projectPath: "/project",
    routineRunId: "run-routine",
    ownerPath: ".",
    ownerKind: "registered_space" as const,
    spaceId: "root",
  },
};

test("opening a completed Routine merges only the proved target into the catalogue", async () => {
  const api = fakeCatalogApi();
  const owner = { machineId: "machine", participantId: "owner" };
  const sibling = listedSession({ id: "codex:other" });
  api.list = async () => ({ ...listResult([sibling]), owner });
  let calls = 0;
  api.refresh = async (project, activateLinked, target) => {
    expect(project).toBe("/project");
    expect(activateLinked).toBe(false);
    expect(target).toEqual({
      sessionId: routineTarget.sessionId,
      launchId: routineTarget.launchId,
      routineRunId: routineTarget.routine.routineRunId,
      ownerPath: ".",
      ownerKind: "registered_space",
      spaceId: "root",
    });
    calls += 1;
    return { ...listResult([listedSession({ id: routineTarget.sessionId })]), owner };
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");

  await store.getState().loadTarget(routineTarget);

  expect(calls).toBe(1);
  expect(store.getState().sessions.map((row) => row.id)).toEqual([
    sibling.id, routineTarget.sessionId,
  ]);
});

test("Routine target failure stays scoped and can be retried on an older listing", async () => {
  const api = fakeCatalogApi();
  const owner = { machineId: "machine", participantId: "owner" };
  const exact = listedSession({ id: routineTarget.sessionId });
  api.list = async () => ({ ...listResult([]), owner });
  let calls = 0;
  api.refresh = async () => {
    calls += 1;
    if (calls === 1) throw Error("previous peer refused the optional intent");
    return { ...listResult([exact]), owner };
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");

  await store.getState().loadTarget(routineTarget);
  expect(store.getState().sessions).toEqual([]);
  await store.getState().loadTarget(routineTarget);
  expect(store.getState().sessions).toEqual([exact]);
  expect(calls).toBe(2);
});

for (const supersession of ["new opener", "new copy"] as const) {
  test(`Routine lookup completion cannot publish after a ${supersession}`, async () => {
    const api = fakeCatalogApi();
    const owner = { machineId: "machine", participantId: "owner" };
    api.list = async () => ({ ...listResult([]), owner });
    const exact = listedSession({ id: routineTarget.sessionId });
    let unblock!: () => void;
    let entered!: () => void;
    const waiting = new Promise<void>((resolve) => { unblock = resolve; });
    const started = new Promise<void>((resolve) => { entered = resolve; });
    api.refresh = async () => {
      entered();
      await waiting;
      return { ...listResult([exact]), owner };
    };
    const store = createAgentSessionCatalogStore(api);
    store.getState().setProject("/project");
    const opener = new AbortController();
    const loading = store.getState().loadTarget(routineTarget, opener.signal);
    await started;
    if (supersession === "new opener") opener.abort();
    else store.getState().setProject("/another-copy");
    unblock();
    await loading;
    expect(store.getState().sessions).toEqual([]);
  });
}

test("a targeted Routine response cannot introduce a row from a foreign participant", async () => {
  const api = fakeCatalogApi();
  const owner = { machineId: "machine", participantId: "owner" };
  api.list = async () => ({ ...listResult([]), owner });
  api.refresh = async () => ({
    ...listResult([listedSession({ id: routineTarget.sessionId })]),
    owner: { ...owner, participantId: "foreign" },
  });
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().loadTarget(routineTarget);
  expect(store.getState().sessions).toEqual([]);
});

test("catalog drops a list response that arrives after a project switch", async () => {
  const api = fakeCatalogApi();
  let releaseFirst!: () => void;
  const firstList = new Promise<void>((resolve) => {
    releaseFirst = resolve;
  });
  api.list = async (projectPath) => {
    api.calls.push(`list:${projectPath}`);
    if (projectPath === "/old") await firstList;
    return listResult([listedSession({ id: `codex:${projectPath}` })]);
  };
  const store = createAgentSessionCatalogStore(api);

  store.getState().setProject("/old");
  const stale = store.getState().load();
  store.getState().setProject("/project");
  await store.getState().load();
  releaseFirst();
  await stale;

  expect(store.getState().sessions.map((session) => session.id)).toEqual([
    "codex:/project",
  ]);
});

test("pending new-session terminal hands off to its CLI session", async () => {
  const api = fakeCatalogApi();
  const store = createAgentSessionCatalogStore(api, () =>
    Date.parse("2026-09-29T10:00:00Z"),
  );
  store.getState().setProject("/project");
  await store.getState().load();

  const pendingId = await store
    .getState()
    .openNewSessionTerminal(rootScope, "New session");
  await flushPromises();

  expect(pendingId).toBe("new-session:pty-1");
  expect(store.getState().sessions.map((session) => session.id)).toEqual([
    "new-session:pty-1",
  ]);

  api.listed = [
    listedSession({
      id: "codex:started",
      cwd: "/project",
      lastActivityAt: "2026-09-29T10:00:03Z",
    }),
  ];
  await store.getState().load();

  const state = store.getState();
  expect(api.calls.slice(-3)).toEqual([
    "list:/project",
    "register:pty-1:codex:started",
    "list:/project",
  ]);
  expect(state.pendingHandoffs).toEqual({
    "new-session:pty-1": "codex:started",
  });
  expect(state.pendingTerminals).toEqual([]);
  expect(state.sessions.map((session) => session.id)).toEqual([
    "codex:started",
  ]);
  expect(state.sessions[0]?.runtime).toEqual({ ptyId: "pty-1", live: true });
});

test("a recognized new-session terminal takes its runtime only from the read-model", async () => {
  const api = fakeCatalogApi();
  const store = createAgentSessionCatalogStore(api, () =>
    Date.parse("2026-09-29T10:00:00Z"),
  );
  store.getState().setProject("/project");
  await store.getState().openNewSessionTerminal(rootScope, "New session");
  await flushPromises();
  api.listed = [
    listedSession({
      id: "codex:started",
      cwd: "/project",
      lastActivityAt: "2026-09-29T10:00:03Z",
    }),
  ];
  await store.getState().load();
  expect(store.getState().sessions[0]?.runtime?.ptyId).toBe("pty-1");

  // A list that shows the terminal at another session takes it from this one.
  api.listed = [...api.listed, listedSession({ id: "codex:next" })];
  api.surfaces.set("pty-1", "codex:next");
  await store.getState().load();
  expect(store.getState().sessions[0]?.runtime).toBe(undefined);
  expect(store.getState().sessions[1]?.runtime?.ptyId).toBe("pty-1");
  expect(api.calls.filter((call) => call.startsWith("register:"))).toEqual([
    "register:pty-1:codex:started",
  ]);
});

test("closing a recognized new-session terminal removes the session runtime", async () => {
  const api = fakeCatalogApi();
  const store = createAgentSessionCatalogStore(api, () =>
    Date.parse("2026-09-29T10:00:00Z"),
  );
  store.getState().setProject("/project");
  await store.getState().openNewSessionTerminal(rootScope, "New session");
  await flushPromises();
  api.listed = [
    listedSession({
      id: "codex:started",
      cwd: "/project",
      lastActivityAt: "2026-09-29T10:00:03Z",
    }),
  ];
  await store.getState().load();

  await store.getState().closeTerminal("codex:started", "pty-1");

  const state = store.getState();
  expect(api.calls.includes("close:pty-1")).toBe(true);
  expect(state.sessions.map((session) => session.id)).toEqual([
    "codex:started",
  ]);
  expect(state.sessions[0]?.runtime?.ptyId).toBe(undefined);
  expect(state.reentryResults).toEqual({});
});

test("a new-session terminal stays pending while its registration fails", async () => {
  const api = fakeCatalogApi();
  api.registerTerminal = async ({ ptyId, agentSessionId }) => {
    api.calls.push(`register:${ptyId}:${agentSessionId}`);
    throw new Error("writer refused");
  };
  const store = createAgentSessionCatalogStore(api, () =>
    Date.parse("2026-09-29T10:00:00Z"),
  );
  store.getState().setProject("/project");
  await store.getState().openNewSessionTerminal(rootScope, "New session");
  await flushPromises();
  api.listed = [
    listedSession({
      id: "codex:started",
      cwd: "/project",
      lastActivityAt: "2026-09-29T10:00:03Z",
    }),
  ];
  const warn = console.warn;
  console.warn = () => undefined;
  try {
    await store.getState().load();
  } finally {
    console.warn = warn;
  }

  const state = store.getState();
  expect(api.calls.slice(-2)).toEqual([
    "list:/project",
    "register:pty-1:codex:started",
  ]);
  expect(state.pendingHandoffs).toEqual({});
  expect(state.sessions.map((session) => session.id)).toEqual([
    "codex:started",
    "new-session:pty-1",
  ]);
  expect(state.sessions[0]?.runtime).toBe(undefined);
  expect(state.sessions[1]?.runtime?.ptyId).toBe("pty-1");
});

test("a session another terminal runs is not recognized for a new-session terminal", async () => {
  const api = fakeCatalogApi();
  const store = createAgentSessionCatalogStore(api, () =>
    Date.parse("2026-09-29T10:00:00Z"),
  );
  store.getState().setProject("/project");
  await store.getState().openNewSessionTerminal(rootScope, "New session");
  await flushPromises();
  api.listed = [
    listedSession({
      id: "codex:elsewhere",
      cwd: "/project",
      lastActivityAt: "2026-09-29T10:00:03Z",
      runtime: { ptyId: "pty-other", live: true },
    }),
  ];
  await store.getState().load();

  expect(api.calls.some((call) => call.startsWith("register:"))).toBe(false);
  expect(store.getState().pendingTerminals.map((item) => item.ptyId)).toEqual([
    "pty-1",
  ]);
});

test("re-entry result and session terminal belong to the catalog, not a screen", async () => {
  const api = fakeCatalogApi();
  const session = listedSession({ id: "codex:history" });
  api.listed = [session];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();

  await store.getState().reenter(session);
  await flushPromises();

  const state = store.getState();
  expect(state.reentryResults["codex:history"]?.ptyId).toBe(
    "pty-resume-codex:history",
  );
  expect(state.reenteringSessionIds.has("codex:history")).toBe(false);
  expect(state.sessions[0]?.runtime?.ptyId).toBe("pty-resume-codex:history");
  expect(state.sessions[0]?.runtime?.live).toBe(true);

  await store
    .getState()
    .closeTerminal("codex:history", "pty-resume-codex:history");
  expect(api.calls.includes("close:pty-resume-codex:history")).toBe(true);
  expect(store.getState().reentryResults).toEqual({});
  expect(store.getState().sessions[0]?.runtime?.ptyId).toBe(undefined);
});

test("repeated open of one session joins its re-entry instead of a second resume", async () => {
  const api = fakeCatalogApi();
  const session = listedSession({ id: "codex:history" });
  api.listed = [session];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();

  await Promise.all([
    store.getState().reenter(session),
    store.getState().reenter(session),
  ]);

  expect(api.calls.filter((call) => call.startsWith("reenter:"))).toEqual([
    "reenter:codex:history",
  ]);
});

test("observed sessions and fast-refresh demand are reference counted", () => {
  const store = createAgentSessionCatalogStore(fakeCatalogApi());

  const releaseA = store.getState().observeSession("codex:a");
  const releaseB = store.getState().observeSession("codex:a");
  const releaseDemandA = store.getState().requestFastRefresh();
  const releaseDemandB = store.getState().requestFastRefresh();
  expect(store.getState().observedSessionIds).toEqual({ "codex:a": 2 });
  expect(store.getState().fastRefreshDemand).toBe(2);

  releaseA();
  releaseA();
  releaseDemandA();
  expect(store.getState().observedSessionIds).toEqual({ "codex:a": 1 });
  expect(store.getState().fastRefreshDemand).toBe(1);

  releaseB();
  releaseDemandB();
  expect(store.getState().observedSessionIds).toEqual({});
  expect(store.getState().fastRefreshDemand).toBe(0);
});

test("an exited session terminal stops being live for every consumer", async () => {
  const api = fakeCatalogApi();
  const listed = listedSession({
    id: "codex:live",
    runtime: { live: true, ptyId: "pty-listed" },
  });
  const history = listedSession({ id: "codex:history" });
  api.listed = [listed, history];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  await store.getState().reenter(history);
  const pendingId = await store
    .getState()
    .openNewSessionTerminal(rootScope, "New session");
  await flushPromises();

  api.listed = [{ ...listed, runtime: { live: false } }, history];
  api.surfaces.clear();
  store.getState().releaseTerminal("pty-listed");
  store.getState().releaseTerminal("pty-resume-codex:history");
  store.getState().releaseTerminal("pty-1");
  await flushPromises();

  const state = store.getState();
  expect(state.sessions.map((session) => session.id)).toEqual([
    "codex:live",
    "codex:history",
  ]);
  expect(state.sessions.every((session) => !session.runtime?.ptyId)).toBe(true);
  expect(state.reentryResults).toEqual({});
  expect(pendingId).toBe("new-session:pty-1");
  expect(api.calls.some((call) => call.startsWith("close:"))).toBe(false);
});

test("an unknown terminal exit leaves the catalog untouched", async () => {
  const api = fakeCatalogApi();
  api.listed = [listedSession({ id: "codex:a" })];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  const before = store.getState().sessions;

  store.getState().releaseTerminal("pty-shell");

  expect(store.getState().sessions).toBe(before);
  expect(api.calls).toEqual(["list:/project"]);
});

test("loading a target reads a list that started after the request", async () => {
  const api = fakeCatalogApi();
  let releaseFirst!: () => void;
  const firstList = new Promise<void>((resolve) => {
    releaseFirst = resolve;
  });
  let lists = 0;
  api.list = async (projectPath) => {
    api.calls.push(`list:${projectPath}`);
    lists += 1;
    const listed = api.listed;
    if (lists === 1) await firstList;
    return listResult(listed);
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  const polling = store.getState().load();

  // A routine launch dispatched while an older list is still running.
  api.listed = [listedSession({ id: "codex:launched", launchId: "launch-1" })];
  const opening = store
    .getState()
    .loadTarget({ sessionId: "codex:launched", launchId: "launch-1" });
  releaseFirst();
  await Promise.all([polling, opening]);

  expect(api.calls).toEqual(["list:/project", "list:/project"]);
  expect(store.getState().sessions.map((session) => session.id)).toEqual([
    "codex:launched",
  ]);
});

test("a hot status that takes a terminal without naming its new session keeps it until the full list it starts", async () => {
  const api = fakeCatalogApi();
  const old = listedSession({ id: "claude:old", source: "claude" });
  api.listed = [old];
  api.surfaces.set("pty-1", "claude:old");
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  const followed: (string | undefined)[] = [];
  store.subscribe((state, previous) => {
    const follow = agentSessionTerminalFollow(previous, state);
    if (follow) {
      followed.push(
        follow({ sessionId: "claude:old", launchId: null })?.sessionId,
      );
    }
  });

  // The agent in the terminal went on to a session the catalog has not read.
  api.listed = [old, listedSession({ id: "claude:new", source: "claude" })];
  api.surfaces.set("pty-1", "claude:new");
  let releaseList!: () => void;
  const listGate = new Promise<void>((resolve) => {
    releaseList = resolve;
  });
  const list = api.list;
  api.list = async (projectPath) => {
    await listGate;
    return list(projectPath);
  };
  await store.getState().loadHotStatus(["claude:old"]);
  const runtimeOf = (id: string) =>
    store.getState().sessions.find((session) => session.id === id)?.runtime;
  expect(runtimeOf("claude:old")?.ptyId).toBe("pty-1");

  releaseList();
  await flushPromises();
  expect(api.calls).toEqual([
    "list:/project",
    "hot:claude:old",
    "list:/project",
  ]);
  expect(runtimeOf("claude:old")).toBe(undefined);
  expect(runtimeOf("claude:new")?.ptyId).toBe("pty-1");
  expect(followed).toEqual(["claude:new"]);
});

test("a re-entry terminal the read-model lists at another session leaves the resumed session", async () => {
  const api = fakeCatalogApi();
  const history = listedSession({ id: "claude:history", source: "claude" });
  api.listed = [history];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  await store.getState().reenter(history);
  await flushPromises();
  const ptyId = "pty-resume-claude:history";
  expect(store.getState().reentryResults["claude:history"]?.ptyId).toBe(ptyId);

  api.listed = [
    history,
    listedSession({
      id: "claude:new",
      source: "claude",
      status: {
        state: "running",
        source: "native_status_reader",
        confidence: "exact",
      },
    }),
  ];
  api.surfaces.set(ptyId, "claude:new");
  await store.getState().load();

  const state = store.getState();
  expect(state.reentryResults).toEqual({});
  expect(
    state.sessions.map((session) => [session.id, session.runtime?.ptyId]),
  ).toEqual([
    ["claude:history", undefined],
    ["claude:new", ptyId],
  ]);
});

test("a live terminal a full list shows at no session stays with its last session until a list names the new one", async () => {
  const api = fakeCatalogApi();
  const old = listedSession({ id: "claude:s1", source: "claude" });
  api.listed = [old];
  api.surfaces.set("pty-1", "claude:s1");
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  const followed: (string | undefined)[] = [];
  store.subscribe((state, previous) => {
    const follow = agentSessionTerminalFollow(previous, state);
    if (follow) {
      followed.push(
        follow({ sessionId: "claude:s1", launchId: null })?.sessionId,
      );
    }
  });
  const runtimeOf = (id: string) =>
    store.getState().sessions.find((session) => session.id === id)?.runtime;

  // After `/clear` the surface belongs to a session the catalog lists only
  // after its first prompt.
  api.surfaces.set("pty-1", "claude:s2");
  await store.getState().load();
  expect(runtimeOf("claude:s1")?.ptyId).toBe("pty-1");
  expect([...store.getState().unlistedTerminalPtyIds]).toEqual(["pty-1"]);
  await store.getState().load({ force: true });
  expect(runtimeOf("claude:s1")?.ptyId).toBe("pty-1");
  expect(followed).toEqual([]);

  api.listed = [old, listedSession({ id: "claude:s2", source: "claude" })];
  await store.getState().load();
  expect(runtimeOf("claude:s1")).toBe(undefined);
  expect(runtimeOf("claude:s2")?.ptyId).toBe("pty-1");
  expect(store.getState().unlistedTerminalPtyIds.size).toBe(0);
  expect(followed).toEqual(["claude:s2"]);
});

test("an unlisted terminal that exits leaves its last session", async () => {
  const api = fakeCatalogApi();
  api.listed = [listedSession({ id: "claude:s1", source: "claude" })];
  api.surfaces.set("pty-1", "claude:s1");
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  api.surfaces.set("pty-1", "claude:s2");
  await store.getState().load();

  api.surfaces.delete("pty-1");
  store.getState().releaseTerminal("pty-1");
  await flushPromises();
  expect(store.getState().sessions[0]?.runtime).toBe(undefined);
  expect(store.getState().unlistedTerminalPtyIds.size).toBe(0);
});

test("accepted managed spawn detaches on project change and restores host pending identity", async () => {
  const api = fakeCatalogApi();
  const restored = {
    ptyId: "pty-host-a",
    name: "New session",
    cwd: "/project",
    shell: "sh",
    rows: 30,
    cols: 120,
    projectAddress: { machineId: "a", projectId: "a" },
    instanceId: "runtime-a",
    spaceId: null,
    createdAt: "2026-09-29T10:00:00Z",
    live: true,
  };
  let release!: (value: typeof restored) => void;
  api.spawnTerminal = () =>
    new Promise((resolve) => {
      release = resolve;
    });
  api.list = async (projectPath) => ({
    ...listResult([]),
    projectPath,
    pendingTerminals: projectPath === "/project" ? [restored] : [],
  });
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  const accepted = store
    .getState()
    .openNewSessionTerminal(rootScope, "New session");
  store.getState().setProject("/other");
  release(restored);
  expect(await accepted).toBeNull();
  expect(api.calls.some((call) => call.startsWith("close:"))).toBe(false);
  await store.getState().load();
  expect(store.getState().pendingTerminals).toEqual([]);
  store.getState().setProject("/project");
  await store.getState().load();
  expect(
    store.getState().pendingTerminals.map((pending) => pending.id),
  ).toEqual(["new-session:pty-host-a"]);
  const bound = listedSession({
    id: "cli:actual",
    runtime: { ptyId: "pty-host-a", live: true },
  });
  api.list = async () => ({ ...listResult([bound]), pendingTerminals: [] });
  await store.getState().load();
  expect(store.getState().pendingHandoffs).toEqual({
    "new-session:pty-host-a": "cli:actual",
  });
  expect(store.getState().sessions.map((row) => row.id)).toEqual([
    "cli:actual",
  ]);
});

test("unknown pending spawn checks the original host attempt and never spawns twice", async () => {
  const { RuntimeOutcomeUnknownError } =
    await import("@/platform/runtime/client");
  const api = fakeCatalogApi();
  let accepted: import("@/platform/terminal").PanelTerminal | undefined;
  let spawns = 0;
  api.spawnTerminal = async (cwd, _project, title, attemptId) => {
    spawns++;
    accepted = {
      ptyId: "lost-reply",
      cwd,
      shell: "sh",
      cols: 80,
      rows: 24,
      name: title,
      spaceId: null,
      createdAt: "2026-10-31T00:00:00Z",
      live: true,
      attemptId,
      instanceId: "host",
      projectAddress: { machineId: "m", projectId: "p" },
    };
    throw new RuntimeOutcomeUnknownError("unknown");
  };
  let admitted = false;
  api.refresh = async (_project, _activate, _routine, attempt) => {
    if (accepted) expect(attempt?.id).toBe(accepted.attemptId);
    return {
      ...listResult([]),
      pendingTerminals: accepted ? [accepted] : [],
      terminalResolution: admitted && attempt && accepted
        ? { id: attempt.id, ptyId: accepted.ptyId }
        : undefined,
    };
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown");
  // Seeing a row in an aggregated list is not proof from the original owner.
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown");
  admitted = true;
  expect(
    await store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).toBe("new-session:lost-reply");
  expect(spawns).toBe(1);
  expect(store.getState().pendingTerminals).toHaveLength(1);
  accepted = undefined;
  await store.getState().load({ force: true });
  expect(store.getState().pendingTerminals).toEqual([]);
});

test("a changed runtime instance resolves an unknown old spawn without replay", async () => {
  const { RuntimeOutcomeUnknownError } =
    await import("@/platform/runtime/client");
  const api = fakeCatalogApi();
  let instance = "original";
  api.list = async () => ({ ...listResult([]), terminalInstanceId: instance });
  api.refresh = async (_project, _activate, _routine, attempt) => {
    expect(attempt?.instanceId).toBe("original");
    return {
      ...listResult([]),
      terminalInstanceId: instance,
      pendingTerminals: [],
      terminalResolution: attempt && instance === "restarted"
        ? { id: attempt.id, ptyId: null }
        : undefined,
    };
  };
  let spawns = 0;
  api.spawnTerminal = async () => {
    spawns++;
    throw new RuntimeOutcomeUnknownError("unknown");
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown");
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown");
  expect(spawns).toBe(1);
  instance = "restarted";
  expect(
    await store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).toBeNull();
  expect(spawns).toBe(1);
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown");
  expect(spawns).toBe(2);
});

test("a pending attempt in Space A is not the start result of Space B", async () => {
  const { RuntimeOutcomeUnknownError } =
    await import("@/platform/runtime/client");
  const api = fakeCatalogApi();
  const scopes: string[] = [];
  api.spawnTerminal = async (cwd) => {
    scopes.push(cwd);
    if (cwd === rootScope.path)
      throw new RuntimeOutcomeUnknownError("unknown A");
    return { ptyId: "other-space", cwd };
  };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown A");
  const child = {
    ...rootScope,
    id: "child",
    scopeId: "child",
    kind: "space" as const,
    path: "/project/child",
  };
  expect(
    await store.getState().openNewSessionTerminal(child, "New session"),
  ).toBe("new-session:other-space");
  await expect(
    store.getState().openNewSessionTerminal(rootScope, "New session"),
  ).rejects.toThrow("unknown A");
  expect(scopes).toEqual([rootScope.path, child.path]);
});

test("stale linked session callbacks cannot reenter or close through a newer admission", async () => {
  const api = fakeCatalogApi();
  const row = listedSession({
    id: "codex:linked",
    owner: { machineId: "b", participantId: "owner-b" },
    linked: {
      address: { machineId: "b", projectId: "project-b" },
      groupId: "group",
      originAdmission: "origin",
      targetAdmission: "member-old",
      machineName: "B",
      projectPath: "/b",
      available: true,
      lease: "old",
    },
    runtime: { ptyId: "pty-b", live: true },
  });
  api.listed = [row];
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/project");
  await store.getState().load();
  api.listed = [{ ...row, linked: { ...row.linked!, targetAdmission: "member-new", lease: "new" } }];
  await store.getState().load();
  await store.getState().reenter(row);
  await store.getState().closeTerminal(row.id, "pty-b", row);
  expect(api.calls.some(call => call.startsWith("reenter:") || call.startsWith("close:"))).toBe(false);
});


test("explicit linked admission queues behind a passive poll, but never retargets", async () => {
  const api = fakeCatalogApi();
  let gate = Promise.withResolvers<void>();
  const admitted: Array<[string, boolean | undefined]> = [];
  api.list = async () => { await gate.promise; return listResult([]); };
  api.refresh = async (project, activate) => { admitted.push([project, activate]); return listResult([]); };
  const store = createAgentSessionCatalogStore(api);
  store.getState().setProject("/a");
  const poll = store.getState().load();
  const retry = store.getState().load({ force: true, activateLinked: true });
  gate.resolve();
  await Promise.all([poll, retry]);
  expect(admitted).toEqual([["/a", true]]);
  await store.getState().load({ force: true });
  expect(admitted).toEqual([["/a", true], ["/a", false]]);

  gate = Promise.withResolvers<void>();
  const late = store.getState().load();
  const stale = store.getState().load({ force: true, activateLinked: true });
  store.getState().setProject("/b");
  store.getState().setProject("/a");
  gate.resolve();
  await Promise.all([late, stale]);
  expect(admitted).toEqual([["/a", true], ["/a", false]]);
});
