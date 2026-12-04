import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import {
  clearNativeMocks,
  emitNativeTestEvent,
  mockNativeIpc,
  mockNativeWindow,
} from "@/platform/native/testing";
import { listenAppProcessChanges } from "./apps-api";

test("App process changes subscribe only to the current project window", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  mockNativeWindow("project-a");
  const calls: Array<{ command: string; args: unknown }> = [];
  mockNativeIpc((command, args) => {
    calls.push({ command, args });
    if (command === "plugin:event|listen") return 1;
    if (command === "plugin:event|unlisten") return null;
    throw new Error(`Unexpected native event command: ${command}`);
  });
  try {
    const unlisten = await listenAppProcessChanges("/project/a", () => {});
    expect(calls[0]).toMatchObject({
      command: "plugin:event|listen",
      args: {
        event: "app-process:changed",
        target: { kind: "Window", label: "project-a" },
      },
    });
    unlisten();
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("a delayed App process change from the former project cannot refresh the new project", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  mockNativeWindow("same-window");
  mockNativeIpc(() => null, { shouldMockEvents: true });
  const received: string[] = [];
  try {
    const unlisten = await listenAppProcessChanges("/project/current", (owner) =>
      received.push(owner),
    );
    // The same native window can be reused across Projects. Even the owner
    // path of an overlapping Project may be identical; the source is not.
    await emitNativeTestEvent("app-process:changed", {
      projectPath: "/project/former",
      ownerDirectory: "/project/shared/app",
    });
    expect(received).toEqual([]);
    await emitNativeTestEvent("app-process:changed", {
      projectPath: "/project/current",
      ownerDirectory: "/project/shared/app",
    });
    expect(received).toEqual(["/project/shared/app"]);
    unlisten();
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
