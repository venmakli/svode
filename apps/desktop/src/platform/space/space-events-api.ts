import {
  listenRelocationSignal,
  listenScopedSignal,
  type ProjectSpacesSignal,
  type RuntimeRefreshSignal,
  type ContentRelocationDto,
  type ContentRelocationSignal,
} from "@/platform/runtime/signals";
import type { UnlistenFn } from "@/platform/native/events";

export interface SpaceSyncedEventDto {
  projectPath: string;
  spaceId: string | null;
}

export function listenSpaceSynced(
  projectPath: string,
  handler: (payload: SpaceSyncedEventDto) => void,
): Promise<UnlistenFn> {
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      if (
        signal.name === "space:synced" &&
        signal.payload.projectPath === projectPath
      )
        handler(signal.payload);
    },
  );
}

export function listenProjectSpacesChanged(
  projectPath: string,
  handler: (signal: ProjectSpacesSignal | RuntimeRefreshSignal) => void,
): Promise<UnlistenFn> {
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      switch (signal.name) {
        case "runtime:refresh":
        case "spaces:list_changed":
        case "space:added":
        case "space:removed":
        case "space:status_changed":
          if (signal.payload.projectPath === projectPath) handler(signal);
      }
    },
  );
}

/** A path a content move left and where the same content is after it. */
export type { ContentRelocationDto };
export type ContentRelocationEventDto = ContentRelocationSignal;

export const listenContentRelocation = listenRelocationSignal;
