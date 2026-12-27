import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import {
  getActiveContentSelection,
  openArtifact,
  registerActiveContentDeactivation,
} from "../src/features/artifact";
import { useEditorStore } from "../src/features/editor/model";
import {
  getCachedDocumentValue,
  getDocumentBaseline,
  getDocumentCacheKey,
  setCachedDocumentValue,
  setDocumentBaseline,
} from "../src/features/editor/model/plate-document-cache";
import { getRootOpeningEpoch } from "../src/features/space";
import { useSpaceStore, type SpaceInfo } from "../src/features/space/model";
import {
  clearNativeMocks,
  mockNativeIpc,
} from "../src/platform/native/testing";
import { invokeRuntime } from "../src/platform/runtime/client";
import {
  listenFileSignal,
  spaceWatchReady,
} from "../src/platform/runtime/signals";

const projectId = "same/record";
const spaceId = String.raw`same\space:"`;
const copyKey = (machine: string, space?: string) =>
  `svode-remote:${JSON.stringify(space ? [machine, projectId, space] : [machine, projectId])}`;

function info(key: string, name: string): SpaceInfo {
  return {
    id: key,
    name,
    path: key,
    description: "",
    icon: "",
    hasSchema: false,
    hasSpaces: true,
    status: "ready",
    lastOpened: null,
    lfsState: "n/a",
  };
}

test("tree, current Page, draft and subscriptions belong to the selected project copy", async () => {
  const dom = new JSDOM("");
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
  const savedStore = useSpaceStore.getState();
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });

  const projectA = copyKey("A");
  const projectB = copyKey("B");
  const spaceA = copyKey("A", spaceId);
  const spaceB = copyKey("B", spaceId);
  const page = "Plan.md";
  let copySession = 0;
  let selectedProject = "";
  let deliverSignal: ((signal: unknown) => void) | undefined;
  let releaseRead: ((value: unknown) => void) | undefined;
  const openings: string[] = [];
  const watched: string[] = [];
  const replies: string[] = [];

  mockNativeIpc(
    (command, input) => {
      const args = input as {
        request: {
          type: string;
          operation?: string;
          params?: Record<string, string>;
        };
        channel?: { onmessage: (signal: unknown) => void };
        copySession?: number;
      };
      // A local filesystem or scaffold command would fail this fixture.
      expect(command).toBe("runtime_request");
      const { operation, params = {} } = args.request;
      if (args.request.type === "connect_signals") {
        deliverSignal = args.channel?.onmessage;
        return 1;
      }
      const key = params.space ?? params.spacePath;
      switch (operation) {
        case "open_project":
          expect(args.copySession).toBeUndefined();
          selectedProject = params.id;
          openings.push(selectedProject);
          return {
            kind: "opened",
            copySession: ++copySession,
            config: { name: "Project", icon: "" },
            project: info(selectedProject, "Project"),
          };
        case "list_spaces":
          expect(key).toBe(selectedProject);
          return [info(key === projectA ? spaceA : spaceB, "Notes")];
        case "list_tree_children":
          expect(
            key === selectedProject ||
              key === (selectedProject === projectA ? spaceA : spaceB),
          ).toBe(true);
          return [
            {
              name: page,
              path: page,
              title: selectedProject === projectA ? "Tree A" : "Tree B",
              icon: null,
              has_changes: false,
              has_schema: false,
              children: [],
            },
          ];
        case "watch_space":
          expect(args.copySession).toBe(copySession);
          watched.push(key);
          return null;
        case "unwatch_space":
          expect(args.copySession).toBe(copySession);
          return null;
        case "read_page":
          return new Promise((resolve) => {
            releaseRead = resolve;
          });
        default:
          throw new Error(`Unexpected operation ${operation}`);
      }
    },
    { rawRuntimeRequests: true },
  );

  const spaceStore = useSpaceStore.getState();
  const open = spaceStore.openRoot;
  const tree = (key: string) =>
    useSpaceStore.getState().fileTrees[key]?.[0]?.title;
  const selected = () => getActiveContentSelection().selection;
  const showPage = (spaceId: string) =>
    openArtifact({ spaceId, path: page, sourceShape: "file" });
  const editor = useEditorStore.getState();
  const versionA = getDocumentCacheKey(spaceA, page);
  const versionB = getDocumentCacheKey(spaceB, page);
  let releaseListener = () => {};
  try {
    expect(await open(projectA)).toBe("opened");
    expect(tree(projectA)).toBe("Tree A");
    await spaceStore.loadTreeChildren(spaceA);
    expect(tree(spaceA)).toBe("Tree A");
    showPage(spaceA);
    const pageInA = selected();
    expect(pageInA).not.toBeNull();

    editor.markUnsaved(spaceA, page);
    setDocumentBaseline(versionA, { body: "Source A", version: "A1" });
    setCachedDocumentValue(spaceA, page, [
      { type: "p", children: [{ text: "Draft A" }] },
    ]);

    const unregister = registerActiveContentDeactivation(() =>
      Promise.resolve("blocked" as const),
    );
    try {
      expect(await open(projectB)).toBe("failed");
      expect(openings).toEqual([projectA]);
      expect(selected()).toEqual(pageInA);
      expect(editor.hasUnsaved(spaceA, page)).toBe(true);
    } finally {
      unregister();
    }

    // The explicit switch's final admission must run after the shared
    // content owner's asynchronous deactivation, not just at header click.
    let releaseDeactivation!: (outcome: "ready") => void;
    const pendingGuard = new Promise<"ready">((resolve) => {
      releaseDeactivation = resolve;
    });
    const leave = registerActiveContentDeactivation(() => pendingGuard);
    let admissionCurrent = true;
    try {
      const pendingSwitch = open(projectB, async () => admissionCurrent);
      admissionCurrent = false;
      releaseDeactivation("ready");
      expect(await pendingSwitch).toBe("failed");
      expect(openings).toEqual([projectA]);
      expect(selected()).toEqual(pageInA);
      expect(editor.hasUnsaved(spaceA, page)).toBe(true);
    } finally {
      leave();
    }

    const firstOpening = getRootOpeningEpoch();
    const firstSession = copySession;
    const lateRead = invokeRuntime("read_page", { space: spaceA, path: page });
    const outcome = lateRead.catch(() => "stale");

    expect(await open(projectB)).toBe("opened");
    expect(getRootOpeningEpoch()).toBeGreaterThan(firstOpening);
    expect(tree(projectB)).toBe("Tree B");
    expect(tree(projectA)).toBeUndefined();
    expect(selected()).toBeNull();
    expect(editor.hasUnsaved(spaceB, page)).toBe(false);
    showPage(spaceB);
    expect(selected()).not.toEqual(pageInA);
    setDocumentBaseline(versionB, { body: "Source B", version: "B1" });
    setCachedDocumentValue(spaceB, page, [
      { type: "p", children: [{ text: "Draft B" }] },
    ]);

    const secondOpening = getRootOpeningEpoch();
    expect(await open(projectA)).toBe("opened");
    expect(getRootOpeningEpoch()).toBeGreaterThan(secondOpening);
    expect(tree(projectA)).toBe("Tree A");
    expect(selected()).toEqual(pageInA);
    expect(editor.hasUnsaved(spaceA, page)).toBe(true);
    expect(getDocumentBaseline(versionA)?.version).toBe("A1");
    expect(getDocumentBaseline(versionB)?.version).toBe("B1");
    expect(getCachedDocumentValue(spaceA, page)).toEqual([
      { type: "p", children: [{ text: "Draft A" }] },
    ]);
    expect(getCachedDocumentValue(spaceB, page)).toEqual([
      { type: "p", children: [{ text: "Draft B" }] },
    ]);

    const listener = await listenFileSignal(
      "file:changed",
      (event) => {
        replies.push(event.path);
      },
      spaceA,
    );
    releaseListener = listener;
    expect(watched).toEqual([spaceA]);
    deliverSignal?.({
      name: "file:changed",
      payload: { space: spaceA, path: "old.md" },
      copySession: firstSession,
    });
    deliverSignal?.({
      name: "file:changed",
      payload: { space: spaceB, path: "other.md" },
      copySession,
    });
    deliverSignal?.({
      name: "file:changed",
      payload: { space: spaceA, path: page },
      copySession,
    });
    expect(replies).toEqual([page]);

    expect(releaseRead).toBeDefined();
    releaseRead?.({ body: "Late A", source_version: "A0" });
    expect(await outcome).toBe("stale");
  } finally {
    releaseListener();
    await spaceWatchReady(spaceA);
    editor.clearUnsaved(spaceA, page);
    useSpaceStore.setState(savedStore, true);
    clearNativeMocks();
    if (previousWindow)
      Object.defineProperty(globalThis, "window", previousWindow);
    else Reflect.deleteProperty(globalThis, "window");
    dom.window.close();
  }
});
