import { useEffect } from "react";
import {
  listenWatchedSpaceDirty,
  listenWatchedSpaceFileEvent,
  listenWatchedSpaceRefresh,
  readWatchedSpacePage,
  unwatchSpaceFiles,
  watchSpaceFiles,
} from "../api/space-watch-actions";
import {
  applySpaceFileEventBatch,
  isSameSpaceFileEvent,
  SPACE_FILE_EVENT_BATCH_MS,
  SPACE_FILE_EVENT_NAMES,
  type QueuedSpaceFileEvent,
  type ResolvedSpaceFileEvent,
} from "../lib/space-file-watch-events";
import { useSpaceStore, type SpaceState } from "../model";

interface WatchTarget {
  spaceId: string;
  spacePath: string;
}

function selectWatchTargets(state: SpaceState): Map<string, WatchTarget> {
  const targets = new Map<string, WatchTarget>();
  const addTarget = (spaceId: string | null, spacePath: string | null) => {
    if (spaceId && spacePath && !targets.has(spacePath)) {
      targets.set(spacePath, { spaceId, spacePath });
    }
  };

  addTarget(state.activeRootId, state.activeRootPath);
  for (const space of state.spaces) {
    if (space.status === "ready") addTarget(space.id, space.path);
  }
  return targets;
}

export function useSpaceFileWatch() {
  useEffect(() => {
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    let flushing = false;
    const queue: ResolvedSpaceFileEvent[] = [];
    const unlisteners: Array<() => void> = [];
    let targets = new Map<string, WatchTarget>();

    const resolveEventTarget = (payload: { space?: string }) => {
      if (payload.space) {
        return targets.get(payload.space) ?? null;
      }
      return targets.size === 1
        ? (targets.values().next().value ?? null)
        : null;
    };

    const flushQueue = () => {
      timer = null;
      if (flushing) return;
      const batch = queue.splice(0, queue.length);
      if (batch.length === 0 || disposed) return;
      flushing = true;

      void applySpaceFileEventBatch({
        events: batch,
        getStore: () => useSpaceStore.getState(),
        readPage: readWatchedSpacePage,
      }).finally(() => {
        flushing = false;
        if (queue.length > 0 && !disposed) {
          timer = setTimeout(flushQueue, SPACE_FILE_EVENT_BATCH_MS);
        }
      });
    };

    const enqueue = (
      eventName: QueuedSpaceFileEvent["eventName"],
      payload: QueuedSpaceFileEvent["payload"],
    ) => {
      if (disposed) return;
      const target = resolveEventTarget(payload);
      if (!target) return;
      queue.push({ eventName, payload, ...target });
      if (timer) clearTimeout(timer);
      timer = setTimeout(flushQueue, SPACE_FILE_EVENT_BATCH_MS);
    };

    for (const eventName of SPACE_FILE_EVENT_NAMES) {
      listenWatchedSpaceFileEvent(eventName, (event) =>
        enqueue(eventName, event.payload),
      ).then((unlisten) => {
        if (disposed) unlisten();
        else unlisteners.push(unlisten);
      });
    }

    listenWatchedSpaceDirty((event) => {
      const target = resolveEventTarget(event.payload);
      if (!target) return;
      if (!isSameSpaceFileEvent(event.payload, target.spacePath)) return;
      if (!event.payload.affectsTree) return;
      useSpaceStore.getState().markTreeDirty(target.spaceId);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlisteners.push(unlisten);
    });

    listenWatchedSpaceRefresh(({ projectPath }) => {
      const state = useSpaceStore.getState();
      if (disposed || state.activeRootPath !== projectPath) return;
      for (const target of targets.values()) state.markTreeDirty(target.spaceId);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlisteners.push(unlisten);
    });

    const updateTargets = (state: SpaceState, previous?: SpaceState) => {
      if (
        previous &&
        state.activeRootId === previous.activeRootId &&
        state.activeRootPath === previous.activeRootPath &&
        state.spaces === previous.spaces
      )
        return;

      const next = selectWatchTargets(state);
      const previousTargets = targets;
      targets = next;

      for (const spacePath of previousTargets.keys()) {
        if (!next.has(spacePath)) {
          void unwatchSpaceFiles(spacePath).catch(reportWatchFailure);
        }
      }
      for (const spacePath of next.keys()) {
        if (!previousTargets.has(spacePath)) {
          void watchSpaceFiles(spacePath).catch(reportWatchFailure);
        }
      }
    };

    const unsubscribe = useSpaceStore.subscribe(updateTargets);
    updateTargets(useSpaceStore.getState());

    return () => {
      disposed = true;
      unsubscribe();
      if (timer) clearTimeout(timer);
      for (const unlisten of unlisteners) unlisten();
      for (const spacePath of targets.keys()) {
        void unwatchSpaceFiles(spacePath).catch(reportWatchFailure);
      }
    };
  }, []);
}

function reportWatchFailure(error: unknown) {
  console.error("Failed to update Space watch:", error);
}
