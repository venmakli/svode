import type { UnlistenFn } from "@/platform/native/events";
import { listenFileSignal, type FileSignal } from "@/platform/runtime/signals";

export type { UnlistenFn };

export type FileEventDto = FileSignal;

type FileEventHandler = (payload: FileEventDto) => void;

export function listenFileCreated(
  handler: FileEventHandler,
  space?: string,
): Promise<UnlistenFn> {
  return listenFileSignal("file:created", handler, space);
}

export function listenFileChanged(
  handler: FileEventHandler,
  space?: string,
): Promise<UnlistenFn> {
  return listenFileSignal("file:changed", handler, space);
}

export function listenFileDeleted(
  handler: FileEventHandler,
  space?: string,
): Promise<UnlistenFn> {
  return listenFileSignal("file:deleted", handler, space);
}
