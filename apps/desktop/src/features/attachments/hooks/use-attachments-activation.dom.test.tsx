import assert from "node:assert/strict";
import { expect, test } from "bun:test";
import { act, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

import {
  closeActiveContent,
  getActiveContentSelection,
} from "@/features/artifact";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { AttachmentsSnapshotDto } from "@/platform/attachments/attachments-api";
import type { AttachmentOwnerRef, AttachmentItem } from "../model/types";
import { useAttachmentsActivation } from "./use-attachments-activation";

test("typed activation and source refresh reject stale owner, marker and request results", async () => {
  // Activation must not select content: start without a selection another
  // test of the process may have left.
  closeActiveContent();
  const dom = new JSDOM("<div id='app'></div>", { url: "http://localhost/" });
  const previous = new Map<string, PropertyDescriptor | undefined>();
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, {
      configurable: true,
      writable: true,
      value,
    });
  }
  const pending: Array<(snapshot: AttachmentsSnapshotDto) => void> = [];
  const interestReady = Promise.withResolvers<void>();
  const observedSpaces: string[] = [];
  let refuseNextInterest = false;
  let publish: ((signal: unknown) => void) | undefined;
  mockNativeIpc(
    (command, args) => {
      if (command !== "runtime_request") return 1;
      const { request, channel } = args as {
        request:
          | { type: "connect_signals" }
          | {
              type: "set_signal_interest";
              enabled: boolean;
              scope:
                | { kind: "project"; project: string }
                | { kind: "space"; project: string; space: string };
            }
          | { type: "call"; operation: string };
        channel?: { onmessage: (signal: unknown) => void };
      };
      if (request.type === "connect_signals") {
        publish = channel?.onmessage;
        return 1;
      }
      if (request.type === "set_signal_interest") {
        expect(request.scope.project).toBe("/repo");
        if (!request.enabled || request.scope.kind === "project") return null;
        observedSpaces.push(request.scope.space);
        if (refuseNextInterest) {
          refuseNextInterest = false;
          throw new Error("Space not ready yet");
        }
        return interestReady.promise;
      }
      expect(request.operation).toBe("attachments_list");
      return new Promise<AttachmentsSnapshotDto>((resolve) => pending.push(resolve));
    },
    { rawRuntimeRequests: true },
  );
  const owner: AttachmentOwnerRef = {
    ownerKey: "root",
    identityKind: "registered-space",
    projectPath: "/repo",
    spaceId: "root",
    spacePath: "/repo",
    ownerPath: ".",
    contentPath: "README.md",
    hasDirectCollection: false,
  };
  const page: AttachmentItem = {
    key: "page:notes.md",
    path: "notes.md",
    contentPath: "notes.md",
    ownerPath: null,
    sourcePath: "notes.md",
    sourceShape: "file",
    kind: "page",
    hasApp: false,
    icon: null,
    displayName: "Notes",
    modified: "2026-09-12T00:00:00Z",
    sizeBytes: null,
    format: "markdown",
    availability: "available",
  };
  const collection: AttachmentItem = {
    ...page,
    key: "collection:tasks",
    path: "tasks",
    kind: "collection",
    ownerPath: "tasks",
    contentPath: null,
    sourcePath: "tasks/schema.yaml",
    sourceShape: "directory",
  };
  const app: AttachmentItem = {
    ...collection,
    key: "app:tool",
    path: "tool",
    kind: "app",
    ownerPath: "tool",
    sourcePath: "tool/app.yaml",
    hasApp: true,
  };
  function snapshot(
    generation: string,
    items = [page, collection, app],
    spacePath = "/repo",
  ): AttachmentsSnapshotDto {
    return {
      owner: {
        projectPath: "/repo",
        spacePath,
        spaceId: spacePath === "/repo" ? null : "other",
        ownerPath: ".",
        repositoryPath: "/repo",
      },
      generation,
      items,
      diagnostics: [],
    };
  }
  let current!: ReturnType<typeof useAttachmentsActivation>;
  function Harness({ target }: { target: AttachmentOwnerRef }) {
    const value = useAttachmentsActivation(target);
    useEffect(() => {
      current = value;
    });
    return null;
  }
  const root = createRoot(dom.window.document.getElementById("app")!);
  try {
    await act(async () => root.render(<Harness target={owner} />));
    expect(observedSpaces).toEqual(["/repo"]);
    expect(pending).toHaveLength(0);
    await act(async () => {
      await current.source.refresh();
      expect(pending).toHaveLength(0);
      interestReady.resolve();
    });
    await act(async () => pending.shift()!(snapshot("one")));
    const invalidate = (projectPath: string, spacePath: string) =>
      publish?.({
        name: "attachments:invalidated",
        payload: {
          projectPath,
          spacePath,
          ownerPath: ".",
          generation: 1,
          changes: [{ path: "notes.md", kind: "page" }],
        },
      });
    await act(async () => {
      invalidate("/other-project", "/repo");
      invalidate("/repo", "/repo/other");
      await Bun.sleep(100);
    });
    expect(pending).toHaveLength(0);
    await act(async () => {
      invalidate("/repo", "/repo");
      await Bun.sleep(100);
    });
    expect(pending).toHaveLength(1);
    await act(async () => pending.shift()!(snapshot("invalidated")));
    expect(current.source.inventory()?.generation).toBe("invalidated");
    for (const item of [
      page,
      {
        ...page,
        kind: "document" as const,
        key: "document:brief.pdf",
        path: "brief.pdf",
      },
      {
        ...page,
        kind: "media" as const,
        key: "media:photo.png",
        path: "photo.png",
      },
    ]) {
      let refresh!: Promise<void>;
      await act(async () => {
        refresh = current.source.refresh();
      });
      await act(async () => {
        pending.shift()!(snapshot(item.key, [item, collection, app]));
        await refresh;
      });
      await act(async () => current.onActivate(item, { itemId: item.key }));
      expect(current.peekTarget?.item.kind).toBe(item.kind);
      await act(async () => current.closePeek());
    }
    for (const item of [collection, app]) {
      await act(async () => current.onActivate(item, { itemId: item.key }));
      expect(getActiveContentSelection().selection).toBe(null);
      expect(current.peekTarget?.item).toEqual(item);
      await act(async () => current.closePeek());
    }
    for (const missing of [collection, app]) {
      const missingHead = {
        ...missing,
        sourceShape: "directory" as const,
        contentPath: null,
        ownerPath: "child",
      };
      let refresh!: Promise<void>;
      await act(async () => {
        refresh = current.source.refresh();
      });
      await act(async () => {
        pending.shift()!(snapshot("missing", [missingHead]));
        await refresh;
      });
      await act(async () =>
        current.onActivate(missingHead, { itemId: missingHead.key }),
      );
      const identity = current.peekTarget?.ownerSession;
      const ready = {
        ...missingHead,
        key: missing.kind === "app" ? "page:child/README.md" : missingHead.key,
        kind:
          missing.kind === "app" ? ("page" as const) : ("collection" as const),
        path: "child/README.md",
        contentPath: "child/README.md",
        hasApp: missing.kind === "app",
        displayName: "Saved",
        icon: "🚀",
      };
      await act(async () => {
        refresh = current.source.refresh();
      });
      await act(async () => {
        pending.shift()!(snapshot("created", [ready]));
        await refresh;
      });
      expect(current.peekTarget?.item).toEqual(ready);
      expect(current.peekTarget?.ownerSession).toEqual(identity);
      expect(current.source.inventory()?.items).toEqual([ready]);
      await act(async () => current.closePeek());
      await act(async () => current.onActivate(ready, { itemId: ready.key }));
      expect(current.peekTarget?.ownerSession?.kind).toBe(
        missing.kind === "app" ? "page" : "collection",
      );
      await act(async () => current.closePeek());
    }
    let handoffRefresh!: Promise<void>;
    await act(async () => {
      handoffRefresh = current.source.refresh();
    });
    await act(async () => {
      pending.shift()!(snapshot("leaf", [page]));
      await handoffRefresh;
    });
    await act(async () => current.onActivate(page, { itemId: page.key }));
    const pageSession = current.peekTarget?.ownerSession;
    await act(async () => current.retargetPeek("Renamed/README.md"));
    const moved = {
      ...page,
      key: "page:Renamed/README.md",
      path: "Renamed/README.md",
      contentPath: "Renamed/README.md",
      ownerPath: "Renamed",
      sourceShape: "directory" as const,
    };
    await act(async () => {
      handoffRefresh = current.source.refresh();
    });
    await act(async () => {
      pending.shift()!(snapshot("moved", [moved]));
      await handoffRefresh;
    });
    expect(current.peekTarget?.item.path).toBe(moved.path);
    expect(current.peekTarget?.ownerSession).toEqual(pageSession);
    const converted = {
      ...moved,
      key: "collection:Renamed",
      kind: "collection" as const,
      hasApp: true,
    };
    await act(async () => {
      handoffRefresh = current.source.refresh();
    });
    await act(async () => {
      pending.shift()!(snapshot("converted", [converted]));
      await handoffRefresh;
    });
    expect(current.peekTarget?.item.kind).toBe("collection");
    expect(current.peekTarget?.ownerSession).toEqual(pageSession);
    await act(async () => current.closePeek());
    let first!: Promise<void>;
    let second!: Promise<void>;
    await act(async () => {
      first = current.source.refresh();
      second = current.source.refresh();
    });
    const old = pending.shift()!;
    const newer = pending.shift()!;
    await act(async () => {
      newer(snapshot("newer", [page]));
      await second;
    });
    await act(async () => {
      old(snapshot("older"));
      await first;
    });
    assert.throws(() => current.onActivate(app, { itemId: app.key }));
    await act(async () => current.onActivate(page, { itemId: page.key }));
    await act(async () => {
      first = current.source.refresh();
    });
    await act(async () => {
      pending.shift()!(snapshot("changed", [{ ...page, kind: "collection" }]));
      await first;
    });
    expect(current.peekTarget).toBe(null);
    assert.throws(() => current.onActivate(page, { itemId: page.key }));
    await act(async () => {
      first = current.source.refresh();
    });
    const previousOwner = pending.shift()!;
    refuseNextInterest = true;
    await act(async () =>
      root.render(
        <Harness
          target={{
            ...owner,
            ownerKey: "other",
            spaceId: "other",
            spacePath: "/repo/other",
          }}
        />,
      ),
    );
    await act(async () => {
      previousOwner(snapshot("late"));
      await first;
    });
    expect(current.source.state.phase).toBe("initial");
    await act(async () =>
      pending.shift()!(snapshot("other", [], "/repo/other")),
    );
    expect(observedSpaces).toEqual(["/repo", "/repo/other"]);
    expect(current.source.state.phase).toBe("ready");
    await act(async () => {
      publish?.({
        name: "space:status_changed",
        payload: {
          projectPath: "/repo",
          spaceId: "other",
          oldStatus: "missing",
          newStatus: "ready",
        },
      });
      await Bun.sleep(100);
    });
    expect(observedSpaces).toEqual(["/repo", "/repo/other", "/repo/other"]);
    await act(async () =>
      pending.shift()!(snapshot("reloaded", [], "/repo/other")),
    );
  } finally {
    interestReady.resolve();
    await act(async () => root.unmount());
    closeActiveContent();
    clearNativeMocks();
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    dom.window.close();
  }
});
