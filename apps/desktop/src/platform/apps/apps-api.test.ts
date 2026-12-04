import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { controlAppProcess, listenAppProcessChanges } from "./apps-api";

test("App process controls use the runtime and changes keep exact project interest", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  let publish: ((signal: unknown) => void) | undefined;
  let releaseCompleted: (() => void) | undefined;
  const released = new Promise<void>((resolve) => {
    releaseCompleted = resolve;
  });
  const calls: Array<{
    type: string;
    scope?: unknown;
    enabled?: boolean;
    operation?: string;
    params?: unknown;
  }> = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel } = args as {
        request: {
          type: string;
          scope?: unknown;
          enabled?: boolean;
          operation?: string;
          params?: unknown;
        };
        channel?: { onmessage: (signal: unknown) => void };
      };
      calls.push(request);
      if (request.type === "connect_signals") {
        publish = channel?.onmessage;
        return 42;
      }
      if (request.type === "set_signal_interest") {
        if (request.enabled === false) releaseCompleted?.();
        return null;
      }
      if (request.operation === "app_process_control") {
        return {
          status: "unavailable",
          runtimeType: "process",
          ownerDirectory: "/project/current/app",
          reason: "process_stopped",
        };
      }
      throw new Error(`Unexpected request: ${request.type}`);
    },
    { rawRuntimeRequests: true },
  );
  const received: string[] = [];
  try {
    const unlisten = await listenAppProcessChanges(
      "/project/current",
      (owner) => received.push(owner),
    );
    expect(calls).toContainEqual({
      type: "set_signal_interest",
      scope: { kind: "project", project: "/project/current" },
      enabled: true,
    });
    // The same physical window can be retargeted between Projects. Even the
    // owner directory can be identical for an overlapping Project.
    publish?.({
      name: "app-process:changed",
      payload: {
        projectPath: "/project/former",
        ownerDirectory: "/project/shared/app",
      },
    });
    expect(received).toEqual([]);
    publish?.({
      name: "app-process:changed",
      payload: {
        projectPath: "/project/current",
        ownerDirectory: "/project/shared/app",
      },
    });
    expect(received).toEqual(["/project/shared/app"]);
    const reply = await controlAppProcess(
      {
        projectPath: "/project/current",
        spacePath: "/project/current",
        spaceId: null,
        ownerPath: "app",
      },
      "stop",
    );
    expect(reply.status).toBe("unavailable");
    expect(calls.at(-1)).toEqual({
      type: "call",
      operation: "app_process_control",
      params: {
        projectPath: "/project/current",
        spaceId: null,
        ownerPath: "app",
        action: "stop",
      },
    });
    unlisten();
    await released;
    expect(calls.at(-1)).toEqual({
      type: "set_signal_interest",
      scope: { kind: "project", project: "/project/current" },
      enabled: false,
    });
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
