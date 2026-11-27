import {
  listenRelocationSignal,
  listenScopedSignal,
  type ProjectSpacesSignal,
  type ContentRelocationDto,
  type ContentRelocationSignal,
} from "@/platform/runtime/signals";
import { listen, type UnlistenFn } from "@/platform/native/events";

export interface SpaceSyncedEventDto {
  projectPath?: string;
  spacePath?: string;
  path?: string;
}

export function listenSpaceSynced(
  handler: (payload: SpaceSyncedEventDto) => void,
): Promise<UnlistenFn> {
  return listen<SpaceSyncedEventDto>("space:synced", (event) =>
    handler(event.payload),
  );
}

/** A Space of a project was added, removed or changed its status. */
export interface ProjectSpacesChangedEventDto {
  projectPath: string;
  spaceId: string;
}

export function listenProjectSpacesChanged(
  projectPath: string,
  handler: (signal: ProjectSpacesSignal) => void,
): Promise<UnlistenFn> {
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      switch (signal.name) {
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
