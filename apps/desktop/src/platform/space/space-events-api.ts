import {
  listenRelocationSignal,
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

const PROJECT_SPACES_EVENTS = [
  "space:added",
  "space:removed",
  "space:status_changed",
] as const;

export async function listenProjectSpacesChanged(
  handler: (payload: ProjectSpacesChangedEventDto) => void,
): Promise<UnlistenFn> {
  const unlisten = await Promise.all(
    PROJECT_SPACES_EVENTS.map((name) =>
      listen<ProjectSpacesChangedEventDto>(name, (event) =>
        handler(event.payload),
      ),
    ),
  );
  return () => {
    for (const dispose of unlisten) dispose();
  };
}

/** A path a content move left and where the same content is after it. */
export type { ContentRelocationDto };
export type ContentRelocationEventDto = ContentRelocationSignal;

export const listenContentRelocation = listenRelocationSignal;
