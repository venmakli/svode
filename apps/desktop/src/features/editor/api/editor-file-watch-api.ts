import {
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
  type FileEventDto,
} from "@/platform/filesystem/file-events-api";
import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import { reindexProject } from "@/platform/space/space-api";

export type EditorFileEvent = FileEventDto;

type EditorFileEventHandler = (event: EditorFileEvent) => void;

export function listenToEditorFileChanged(
  handler: EditorFileEventHandler,
  spacePath: string,
) {
  return listenFileChanged(handler, spacePath);
}

export function listenToEditorFileDeleted(
  handler: EditorFileEventHandler,
  spacePath: string,
) {
  return listenFileDeleted(handler, spacePath);
}

export function listenToEditorFileCreated(
  handler: EditorFileEventHandler,
  spacePath: string,
) {
  return listenFileCreated(handler, spacePath);
}

export function reindexEditorProject(projectPath: string): Promise<void> {
  return reindexProject(projectPath);
}


export const listenToEditorSourceRefresh = listenRuntimeSpaceRefresh;
