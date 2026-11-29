import {
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
  type UnlistenFn,
} from "@/platform/filesystem/file-events-api";
import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";

/** Watcher events of one Space, for the Page detail that shows its files. */
export async function listenPageSourceEvents({
  spacePath,
  onEvent,
  onRefresh,
}: {
  spacePath: string;
  onEvent: (path: string) => void;
  onRefresh: () => void;
}): Promise<UnlistenFn> {
  const unlisteners = await Promise.all([
    listenRuntimeSpaceRefresh(spacePath, onRefresh),
    ...[listenFileCreated, listenFileChanged, listenFileDeleted].map(
      (listenFile) =>
        listenFile((payload) => {
          if (payload.space && payload.space !== spacePath) return;
          onEvent(payload.path);
        }, spacePath),
    ),
  ]);
  return () => {
    for (const unlisten of unlisteners) unlisten();
  };
}
