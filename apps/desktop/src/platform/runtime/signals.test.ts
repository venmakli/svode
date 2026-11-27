import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { listContentTreeChildren } from "@/platform/space/content-tree-api";
import { listenFileSignal, updateSpaceWatch } from "./signals";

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
