import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { create } from "zustand";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

import { createSpaceTreeState, type SpaceTreeState } from "./space-tree-state";
import type { SpaceInfo } from "./types";

type TreeStore = SpaceTreeState & {
  rootSpaces: SpaceInfo[];
  spaces: SpaceInfo[];
  activeRootId: string;
  activeRootPath: string;
  activeSpaceId: null;
};

function openTree(path: string) {
  const root: SpaceInfo = {
    id: "root",
    path,
    name: "Project",
    icon: "",
    description: "",
    hasSchema: false,
    hasSpaces: false,
    lastOpened: null,
    lfsState: "n/a",
    status: "ready",
  };
  return create<TreeStore>()((set, get) => ({
    rootSpaces: [root],
    spaces: [],
    activeRootId: root.id,
    activeRootPath: root.path,
    activeSpaceId: null,
    ...createSpaceTreeState<TreeStore>(set, get),
  })).getState;
}

test("a cold tree restores remote expansion after visiting the local copy", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const globals = {
    window: dom.window,
    localStorage: dom.window.localStorage,
  };
  const previous = Object.keys(globals).map((key) => ({
    key,
    descriptor: Object.getOwnPropertyDescriptor(globalThis, key),
  }));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }

  const remotePath = 'svode-remote:["peer","project"]';
  const localPath = "/project";
  const calls: Array<{ command: string; args: unknown }> = [];
  mockNativeIpc((command, args) => {
    calls.push({ command, args });
    if (command === "navigation_expanded_paths") return ["Local"];
    if (command === "navigation_save_expanded_paths") return null;
    throw new Error(`Unexpected command: ${command}`);
  });
  try {
    const remote = openTree(remotePath);
    await remote().loadExpandedPaths("root");
    expect(remote().expandedPaths.root).toEqual([]);
    remote().toggleExpanded("root", "Notes");
    await remote().loadExpandedPaths("root");
    expect(remote().expandedPaths.root).toEqual(["Notes"]);
    expect(calls).toEqual([]);

    const local = openTree(localPath);
    await local().loadExpandedPaths("root");
    expect(local().expandedPaths.root).toEqual(["Local"]);
    local().toggleExpanded("root", "Local");
    await local().loadExpandedPaths("root");
    expect(local().expandedPaths.root).toEqual([]);
    const localCalls = [
      { command: "navigation_expanded_paths", args: { space: localPath } },
      {
        command: "navigation_save_expanded_paths",
        args: { space: localPath, paths: [] },
      },
    ];
    expect(calls).toEqual(localCalls);

    // Rebuild the consumer and its coordinator while keeping WebView storage.
    const reopened = openTree(remotePath);
    await reopened().loadExpandedPaths("root");
    expect(reopened().expandedPaths.root).toEqual(["Notes"]);
    expect(calls).toEqual(localCalls);
  } finally {
    clearNativeMocks();
    for (const { key, descriptor } of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    dom.window.close();
  }
});
