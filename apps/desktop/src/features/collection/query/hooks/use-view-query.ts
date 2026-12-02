import { useCallback, useEffect, useMemo } from "react";
import {
  listenCollectionQueryInvalidations,
  updateCollectionView,
} from "../../api";
import {
  nextStoredQueryState,
  readSavedViewQueryState,
  resolveViewQuery,
  viewStateStorageKey,
  viewUpdatePatch,
} from "../model/query-utils";
import { handleError } from "../../hooks/error-feedback";
import { usePersonalViewStorage } from "./use-personal-view-storage";
import type {
  UseViewQueryOptions,
  UseViewQueryResult,
  ViewQueryPatch,
} from "../model/types";

export function useViewQuery({
  spacePath,
  projectPath,
  collectionPath,
  viewName,
  schema,
  view,
}: UseViewQueryOptions): UseViewQueryResult {
  const storageKey = useMemo(
    () => viewStateStorageKey(collectionPath, viewName),
    [collectionPath, viewName],
  );
  const {
    value: storedEphemeral,
    status: personalStatus,
    write,
    reload,
  } = usePersonalViewStorage({
    spacePath,
    projectPath,
    collectionPath,
    viewName,
    storageKey,
  });
  const ephemeral = useMemo(
    () =>
      view && storedEphemeral
        ? readSavedViewQueryState(schema, storedEphemeral)
        : null,
    [schema, storedEphemeral, view],
  );

  const reloadLocalQuery = useCallback(() => {
    void reload();
  }, [reload]);

  const resolved = useMemo(
    () => resolveViewQuery(schema, view, ephemeral),
    [ephemeral, schema, view],
  );

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;

    listenCollectionQueryInvalidations({
      spacePath,
      collectionPath,
      onQueryInvalidated: reloadLocalQuery,
    })
      .then((nextUnlisten) => {
        if (disposed) nextUnlisten();
        else unlisten = nextUnlisten;
      })
      .catch((error) => {
        if (!disposed) {
          console.warn("Failed to listen for collection query changes:", error);
        }
      });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [collectionPath, reloadLocalQuery, spacePath]);

  const setLocalQuery = useCallback(
    (patch: ViewQueryPatch) => {
      const next = nextStoredQueryState(
        ephemeral,
        patch,
        resolved.baseViewHash,
      );
      void write(next).catch(handleError);
    },
    [ephemeral, resolved.baseViewHash, write],
  );

  const clearLocalQuery = useCallback(
    (keys?: Array<keyof ViewQueryPatch>) => {
      if (!keys || keys.length === 0) {
        void write(null).catch(handleError);
        return;
      }
      if (!storedEphemeral) return;
      const next = { ...storedEphemeral };
      for (const key of keys) delete next[key];
      void write(next).catch(handleError);
    },
    [storedEphemeral, write],
  );

  const saveForAll = useCallback(
    async (options?: {
      confirmOverwrite?: () => boolean | Promise<boolean>;
    }) => {
      if (
        !view ||
        personalStatus !== "ready" ||
        !resolved.hasLocalChanges ||
        resolved.issues.length > 0
      )
        return null;
      if (resolved.sharedChanged) {
        const confirmed = await options?.confirmOverwrite?.();
        if (!confirmed) return null;
      }
      const updated = await updateCollectionView({
        spacePath,
        collectionPath,
        viewName,
        patch: viewUpdatePatch(resolved.merged),
        projectPath,
      });
      await write(null);
      return updated;
    },
    [
      collectionPath,
      projectPath,
      resolved.hasLocalChanges,
      resolved.issues.length,
      resolved.merged,
      resolved.sharedChanged,
      spacePath,
      personalStatus,
      write,
      view,
      viewName,
    ],
  );

  return useMemo(
    () => ({
      ...resolved,
      ephemeral,
      personalStatus,
      storageKey,
      setLocalQuery,
      clearLocalQuery,
      saveForAll,
      reloadLocalQuery,
    }),
    [
      clearLocalQuery,
      ephemeral,
      reloadLocalQuery,
      resolved,
      personalStatus,
      saveForAll,
      setLocalQuery,
      storageKey,
    ],
  );
}
