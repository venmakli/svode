import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import {
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
} from "@/platform/filesystem/file-events-api";
import type { UnlistenFn } from "@/platform/filesystem/file-events-api";
import {
  collectionFileChangeKind,
  type CollectionFileChangeKind,
} from "../lib/file-refresh-events";

function combineUnlisteners(unlisteners: UnlistenFn[]): UnlistenFn {
  return () => {
    for (const unlisten of unlisteners) unlisten();
  };
}

export async function listenCollectionItemChanges({
  spacePath,
  collectionPath,
  onItemsChanged,
}: {
  spacePath: string;
  collectionPath: string;
  onItemsChanged: () => void;
}): Promise<UnlistenFn> {
  return listenCollectionDataChanges({
    spacePath,
    collectionPath,
    onDataChanged: (kind) => {
      if (kind === "items") onItemsChanged();
    },
  });
}

export async function listenCollectionDataChanges({
  spacePath,
  collectionPath,
  onDataChanged,
}: {
  spacePath: string;
  collectionPath: string;
  onDataChanged: (kind: CollectionFileChangeKind) => void;
}): Promise<UnlistenFn> {
  const unlisteners = await Promise.all([
    listenRuntimeSpaceRefresh(spacePath, () => {
      onDataChanged("schema");
      onDataChanged("items");
    }),
    ...[listenFileCreated, listenFileChanged, listenFileDeleted].map(
      (listenFile) =>
        listenFile((payload) => {
          if (payload.space && payload.space !== spacePath) return;
          const kind = collectionFileChangeKind(payload.path, collectionPath);
          if (kind) onDataChanged(kind);
        }, spacePath),
    ),
  ]);

  return combineUnlisteners(unlisteners);
}

export async function listenCollectionQueryInvalidations({
  spacePath,
  collectionPath,
  onQueryInvalidated,
}: {
  spacePath: string;
  collectionPath: string;
  onQueryInvalidated: () => void;
}): Promise<UnlistenFn> {
  return listenCollectionDataChanges({
    spacePath,
    collectionPath,
    onDataChanged: (kind) => {
      if (kind === "schema") {
        onQueryInvalidated();
      }
    },
  });
}
