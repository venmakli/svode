import { readPage } from "@/platform/pages/pages-api";
import {
  listenSpaceDirty,
  listenSpaceFileEvent,
  unwatchSpace,
  watchSpace,
} from "@/platform/space/space-api";
import {
  listenContentRelocation,
  listenProjectSpacesChanged,
  type ContentRelocationEventDto,
} from "@/platform/space/space-events-api";
import { listenRuntimeRefresh } from "@/platform/runtime/signals";
import type {
  SpaceDirtyEvent,
  SpaceFileEvent,
  SpaceFileEventName,
  WatchedSpacePage,
} from "../model/space-watch-events";

type SpaceFileEventHandler = (event: { payload: SpaceFileEvent }) => void;
type SpaceDirtyEventHandler = (event: { payload: SpaceDirtyEvent }) => void;

export function readWatchedSpacePage(
  spacePath: string,
  pagePath: string,
): Promise<WatchedSpacePage> {
  return readPage(spacePath, pagePath);
}

export function watchSpaceFiles(spacePath: string): Promise<void> {
  return watchSpace(spacePath);
}

export function unwatchSpaceFiles(spacePath: string): Promise<void> {
  return unwatchSpace(spacePath);
}

export function listenWatchedSpaceFileEvent(
  eventName: SpaceFileEventName,
  handler: SpaceFileEventHandler,
): Promise<() => void> {
  return listenSpaceFileEvent(eventName, (event) =>
    handler({ payload: event.payload }),
  );
}

export function listenWatchedSpaceDirty(
  handler: SpaceDirtyEventHandler,
): Promise<() => void> {
  return listenSpaceDirty((event) => handler({ payload: event.payload }));
}

export function listenAgentContentRelocation(
  handler: (event: ContentRelocationEventDto) => void,
): Promise<() => void> {
  return listenContentRelocation(handler);
}

export function listenProjectSpaceChanges(
  projectPath: string,
  handler: () => void,
): Promise<() => void> {
  return listenProjectSpacesChanged(projectPath, handler);
}

export const listenWatchedSpaceRefresh = listenRuntimeRefresh;
