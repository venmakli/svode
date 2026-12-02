import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import {
  getNavigationExpandedPaths,
  saveNavigationExpandedPaths,
} from "./navigation-api";

test("tree expansion of remote and separate local copies is private to the client", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const original = globalThis.localStorage;
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: dom.window.localStorage,
  });
  const calls: string[] = [];
  mockNativeIpc((command, params) => {
    calls.push(command);
    const space = (params as { space: string }).space;
    if (space === "/separate") return { privateClient: true };
    if (command === "navigation_expanded_paths") return ["embedded"];
    return undefined;
  });
  try {
    const a = 'svode-remote:["a","project"]';
    const b = 'svode-remote:["b","project"]';
    await saveNavigationExpandedPaths(a, ["Folder"]);
    expect(await getNavigationExpandedPaths(a)).toEqual(["Folder"]);
    expect(await getNavigationExpandedPaths(b)).toEqual([]);
    expect(calls).toEqual([]);
    await saveNavigationExpandedPaths("/separate", ["private"]);
    expect(await getNavigationExpandedPaths("/separate")).toEqual(["private"]);
    expect(await getNavigationExpandedPaths("/embedded")).toEqual(["embedded"]);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: original,
    });
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
