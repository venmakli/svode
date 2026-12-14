import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { readPage } from "@/platform/pages/pages-api";
import { ensureSpaceScaffold } from "@/platform/space/space-api";
import { listContentTreeChildren } from "@/platform/space/content-tree-api";
import { setActiveHostOwnedProject } from "./copy-address";
import {
  listenFileSignal,
  listenRuntimeSpaceRefresh,
  listenScopedSignal,
  updateSpaceWatch,
} from "./signals";

test("the runtime establishes Space interest before taking the tree snapshot", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const space = "/project/space";
  const calls: string[] = [];
  const changes: string[] = [];
  const watching = Promise.withResolvers<void>();
  const releaseWatch = Promise.withResolvers<void>();
  let publish: ((signal: unknown) => void) | undefined;

  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel, connectionId } = args as {
        request: { type: string; operation: string };
        connectionId?: number;
        channel?: { onmessage: (signal: unknown) => void };
      };
      if (request.type === "connect_signals") {
        publish = channel?.onmessage;
        calls.push("connect");
        return 42;
      }
      calls.push(request.operation);
      if (
        request.operation === "watch_space" ||
        request.operation === "unwatch_space"
      ) {
        expect(connectionId).toBe(42);
      }
      if (request.operation === "watch_space") {
        watching.resolve();
        return releaseWatch.promise;
      }
      return [];
    },
    { rawRuntimeRequests: true },
  );

  try {
    const dispose = await listenFileSignal("file:changed", (payload) => {
      changes.push(payload.path);
    });
    const watch = updateSpaceWatch(space, true);
    const snapshot = listContentTreeChildren(space, null);
    await watching.promise;
    expect(calls).toEqual(["connect", "watch_space"]);

    publish?.({ name: "file:changed", payload: { space, path: "Page.md" } });
    releaseWatch.resolve();
    await watch;
    expect(await snapshot).toEqual([]);
    expect(changes).toEqual(["Page.md"]);
    expect(calls).toEqual(["connect", "watch_space", "list_tree_children"]);

    dispose();
    await updateSpaceWatch(space, false);
    expect(calls.at(-1)).toBe("unwatch_space");
  } finally {
    releaseWatch.resolve();
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("a local host Space finishes preparation and watching before the first README snapshot", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const root = "/project";
  const space = "/project/child";
  const calls: string[] = [];
  const preparation = Promise.withResolvers<void>();
  const reopening = Promise.withResolvers<void>();
  const replacement = Promise.withResolvers<void>();
  const openings = [preparation, reopening, replacement];
  const watch = Promise.withResolvers<void>();
  const watching = Promise.withResolvers<void>();
  setActiveHostOwnedProject(root);
  mockNativeIpc(
    (_, args) => {
      const { request } = args as {
        request: { type: string; operation: string; params: { space: string } };
      };
      if (request.type === "connect_signals") return 42;
      calls.push(request.operation);
      if (request.operation === "ensure_space_scaffold")
        return openings.shift()!.promise;
      if (request.operation === "watch_space") {
        watching.resolve();
        return watch.promise;
      }
      if (request.operation === "read_page")
        return { body: request.params.space };
      throw new Error(request.operation);
    },
    { rawRuntimeRequests: true },
  );
  try {
    const opening = ensureSpaceScaffold(root, space);
    const first = readPage(space, "README.md");
    const subscription = updateSpaceWatch(space, true);
    const second = readPage(space, "README.md");
    expect((await readPage("/other", "README.md")).body).toBe("/other");
    expect(calls).toEqual(["ensure_space_scaffold", "read_page"]);
    preparation.resolve();
    await opening;
    await watching.promise;
    expect(calls.at(-1)).toBe("watch_space");
    expect(calls.filter((op) => op === "read_page")).toHaveLength(1);
    watch.resolve();
    await subscription;
    expect((await first).body).toBe(space);
    expect((await second).body).toBe(space);
    expect(calls.filter((op) => op === "read_page")).toHaveLength(3);

    // Both Spaces are watched. A sibling can fail preparation while an
    // earlier operation still blocks observations throughout this project.
    const sibling = "/project/sibling";
    await updateSpaceWatch(root, true);
    await updateSpaceWatch(sibling, true);
    calls.length = 0;
    const earlier = ensureSpaceScaffold(root, space);
    const later = ensureSpaceScaffold(root, sibling);
    const snapshot = readPage(sibling, "README.md");
    const home = readPage(root, "README.md");
    replacement.reject("Preparation denied");
    await expect(later).rejects.toBe("Preparation denied");
    expect((await readPage("/other", "README.md")).body).toBe("/other");
    expect(calls).toEqual([
      "ensure_space_scaffold",
      "ensure_space_scaffold",
      "read_page",
    ]);
    reopening.resolve();
    await earlier;
    expect((await snapshot).body).toBe(sibling);
    expect((await home).body).toBe(root);
    expect(calls.filter((op) => op === "read_page")).toHaveLength(3);
  } finally {
    preparation.resolve();
    reopening.resolve();
    replacement.resolve();
    watch.resolve();
    setActiveHostOwnedProject(undefined);
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("a scoped signal interest survives until its last consumer leaves", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const scope = {
    kind: "space",
    project: "/project",
    space: "/project/space",
  } as const;
  const updates: boolean[] = [];
  const received: string[] = [];
  const released = Promise.withResolvers<void>();
  let publish: ((signal: unknown) => void) | undefined;
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel, connectionId } = args as {
        request:
          | { type: "connect_signals" }
          | { type: "set_signal_interest"; scope: unknown; enabled: boolean };
        channel?: { onmessage: (signal: unknown) => void };
        connectionId?: number;
      };
      if (request.type === "connect_signals") {
        publish = channel?.onmessage;
        return 51;
      }
      expect(connectionId).toBe(51);
      expect(request.scope).toEqual(scope);
      updates.push(request.enabled);
      if (!request.enabled) released.resolve();
      return null;
    },
    { rawRuntimeRequests: true },
  );

  const signal = {
    name: "routines:invalidated",
    payload: {
      projectPath: scope.project,
      spacePath: scope.space,
      ownerKind: "space",
      ownerPath: ".",
    },
  };
  try {
    const [disposeCatalog, disposeNavigation] = await Promise.all([
      listenScopedSignal(scope, () => received.push("catalog")),
      listenScopedSignal(scope, () => received.push("navigation")),
    ]);
    expect(updates).toEqual([true]);
    disposeCatalog();
    publish?.(signal);
    expect(received).toEqual(["navigation"]);
    disposeNavigation();
    await released.promise;
    expect(updates).toEqual([true, false]);
    publish?.(signal);
    expect(received).toEqual(["navigation"]);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("reconnect invalidation only reloads matching Spaces without fabricating a file event", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  let publish: ((signal: unknown) => void) | undefined;
  mockNativeIpc(
    (_command, args) => {
      const { channel } = args as {
        channel: { onmessage: (signal: unknown) => void };
      };
      publish = channel.onmessage;
      return 42;
    },
    { rawRuntimeRequests: true },
  );

  try {
    const reloads: string[] = [];
    const dispose = await Promise.all([
      listenRuntimeSpaceRefresh("/open", () => reloads.push("root")),
      listenRuntimeSpaceRefresh("/open/child", () => reloads.push("child")),
      listenRuntimeSpaceRefresh("/other", () => reloads.push("other")),
      listenFileSignal("file:changed", () => reloads.push("file")),
    ]);
    publish?.({
      name: "runtime:refresh",
      payload: { projectPath: "/open", spaces: ["/open/child"] },
    });
    expect(reloads).toEqual(["root", "child"]);
    for (const stop of dispose) stop();
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("execution-host interests and device-agent reads carry the copy session, never replay into a replacement window", async () => {
  const { setActiveCopySession } = await import("./copy-address");
  const { listChatAgents, listenAgentsEnabledChanged } =
    await import("@/platform/agent-setup/agent-setup-api");
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  let publish: ((signal: unknown) => void) | undefined;
  let resolveRead!: (value: unknown) => void;
  const pending = new Promise((resolve) => {
    resolveRead = resolve;
  });
  const requests: Array<{
    request: Record<string, unknown>;
    copySession?: number;
  }> = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = args as (typeof requests)[number] & {
        channel?: { onmessage: (signal: unknown) => void };
      };
      requests.push(request);
      if (request.request.type === "connect_signals") {
        publish = request.channel?.onmessage;
        return 42;
      }
      if (request.request.operation === "agent_setup_chat_agents")
        return pending;
      return null;
    },
    { rawRuntimeRequests: true },
  );
  try {
    setActiveCopySession(1);
    let invalidated = 0;
    const dispose = await listenAgentsEnabledChanged(() => invalidated++);
    expect(requests.at(-1)?.request.scope).toEqual({ kind: "execution_host" });
    expect(requests.at(-1)?.copySession).toBe(1);
    publish?.({ name: "agents:enabled-changed", payload: null });
    expect(invalidated).toBe(0);
    const read = listChatAgents();
    expect(requests.at(-1)?.request.operation).toBe("agent_setup_chat_agents");
    expect(requests.at(-1)?.copySession).toBe(1);
    setActiveCopySession(2);
    publish?.({
      name: "agents:enabled-changed",
      payload: null,
      copySession: 1,
    });
    expect(invalidated).toBe(0);
    resolveRead({ agents: [], unoffered: [] });
    await expect(read).rejects.toThrow();
    dispose();
  } finally {
    setActiveCopySession(undefined);
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("Variables read and invalidation stay with their selected execution host", async () => {
  const { setActiveCopySession } = await import("./copy-address");
  const { getAppVariables, listenAppVariablesChanged } =
    await import("@/platform/settings/app-variables-api");
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  let publish: ((signal: unknown) => void) | undefined;
  let resolveRead!: (value: unknown) => void;
  const pending = new Promise((resolve) => {
    resolveRead = resolve;
  });
  const requests: Array<{
    request: Record<string, unknown>;
    copySession?: number;
  }> = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = args as (typeof requests)[number] & {
        channel?: { onmessage: (signal: unknown) => void };
      };
      requests.push(request);
      if (request.request.type === "connect_signals") {
        publish = request.channel?.onmessage;
        return 42;
      }
      if (request.request.operation === "get_app_variables") return pending;
      return null;
    },
    { rawRuntimeRequests: true },
  );
  try {
    setActiveCopySession(1);
    let invalidated = 0;
    const dispose = await listenAppVariablesChanged(() => invalidated++);
    expect(requests.at(-1)?.request.scope).toEqual({ kind: "execution_host" });
    expect(requests.at(-1)?.copySession).toBe(1);
    publish?.({ name: "app-settings:variables-changed", payload: null });
    expect(invalidated).toBe(0);
    publish?.({
      name: "app-settings:variables-changed",
      payload: null,
      copySession: 1,
    });
    expect(invalidated).toBe(1);
    publish?.({
      name: "runtime:refresh",
      payload: { projectPath: "svode-remote:project", spaces: [] },
      copySession: 1,
    });
    expect(invalidated).toBe(2);
    const read = getAppVariables(undefined, {
      projectPath: "svode-remote:project",
      spaceId: null,
    });
    expect(requests.at(-1)?.request.operation).toBe("get_app_variables");
    expect(requests.at(-1)?.copySession).toBe(1);
    setActiveCopySession(2);
    publish?.({
      name: "app-settings:variables-changed",
      payload: null,
      copySession: 1,
    });
    expect(invalidated).toBe(2);
    resolveRead({ entries: [], owners: [] });
    await expect(read).rejects.toThrow();
    dispose();
  } finally {
    setActiveCopySession(undefined);
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
