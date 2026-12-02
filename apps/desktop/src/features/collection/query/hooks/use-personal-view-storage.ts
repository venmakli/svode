import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  readPersonalView,
  writePersonalView,
  listenPersonalViewChanges,
} from "../../api";
import {
  readStoredViewQuery,
  writeStoredViewQuery,
} from "../api/view-query-storage";
import type { StoredViewQueryState } from "../model/types";
import * as m from "@/paraglide/messages.js";
import { RemoteRuntimeActionError } from "@/platform/runtime/client";

type Status = "loading" | "ready" | "saving" | "unavailable";
interface Snapshot {
  key: string;
  source?: "client" | "participant";
  value: StoredViewQueryState | null;
  status: Status;
}

/** The local embedded owner retains its legacy storage; a separately
 * served project gets values only from its participant's host. */
export function usePersonalViewStorage({
  spacePath,
  projectPath,
  collectionPath,
  viewName,
  storageKey,
}: {
  spacePath: string;
  projectPath?: string | null;
  collectionPath: string;
  viewName: string;
  storageKey: string;
}) {
  const address = useMemo(
    () => ({ space: spacePath, projectPath, collectionPath, viewName }),
    [spacePath, projectPath, collectionPath, viewName],
  );
  const key = JSON.stringify([
    spacePath,
    projectPath,
    collectionPath,
    viewName,
  ]);
  const initial: Snapshot = { key, value: null, status: "loading" };
  const [snapshot, setSnapshot] = useState<Snapshot>(initial);
  const current = useRef(snapshot);
  const epoch = useRef(0);
  const readSequence = useRef(0);
  const pending = useRef(false);
  const activeKey = useRef<string | null>(null);

  const record = useCallback((next: Snapshot) => {
    current.current = next;
    setSnapshot(next);
  }, []);

  const reload = useCallback(async () => {
    if (!viewName || pending.current || activeKey.current !== key) return;
    const token = epoch.current;
    const sequence = ++readSequence.current;
    try {
      const reply = await readPersonalView<StoredViewQueryState>(address);
      if (
        epoch.current !== token ||
        readSequence.current !== sequence ||
        pending.current
      )
        return;
      if (reply.owner === "client") {
        // This path is possible only after an explicit embedded runtime answer.
        record({
          key,
          source: "client",
          value: readStoredViewQuery(storageKey),
          status: "ready",
        });
      } else if (reply.owner === "participant") {
        record({
          key,
          source: "participant",
          value: reply.state,
          status: "ready",
        });
      } else {
        throw new RemoteRuntimeActionError(
          m.runtime_error_remote_surface_unavailable(),
        );
      }
    } catch {
      if (epoch.current === token && readSequence.current === sequence) {
        const previous =
          current.current.key === key ? current.current : { key, value: null };
        record({ ...previous, status: "unavailable" });
      }
    }
  }, [address, key, record, storageKey, viewName]);

  useEffect(() => {
    const token = ++epoch.current;
    pending.current = false;
    activeKey.current = key;
    let stop: (() => void) | undefined;
    if (viewName) {
      void (async () => {
        try {
          const release = await listenPersonalViewChanges(address, () => {
            if (epoch.current === token) void reload();
          });
          if (epoch.current !== token) {
            release();
            return;
          }
          stop = release;
        } catch {
          // The authoritative read still exposes an unavailable host; a
          // reconnect or explicit user refresh can retry the read.
        }
        if (epoch.current === token) await reload();
      })();
    }
    return () => {
      epoch.current = token + 1;
      activeKey.current = null;
      stop?.();
    };
  }, [address, key, reload, viewName]);

  const write = useCallback(
    async (value: StoredViewQueryState | null) => {
      const existing = current.current;
      if (
        activeKey.current !== key ||
        existing.key !== key ||
        existing.status !== "ready" ||
        pending.current
      ) {
        throw new RemoteRuntimeActionError(
          m.runtime_error_remote_surface_unavailable(),
        );
      }
      if (existing.source === "client") {
        writeStoredViewQuery(storageKey, value);
        record({ ...existing, value: readStoredViewQuery(storageKey) });
        return;
      }
      const token = epoch.current;
      pending.current = true;
      ++readSequence.current;
      record({ ...existing, status: "saving" });
      try {
        const reply = await writePersonalView(address, value);
        if (epoch.current !== token) return;
        if (reply.owner !== "participant")
          throw new RemoteRuntimeActionError(
            m.runtime_error_remote_surface_unavailable(),
          );
        record({
          key,
          source: "participant",
          value: reply.state,
          status: "ready",
        });
      } catch (error) {
        if (epoch.current === token)
          record({ ...existing, status: "unavailable" });
        throw error;
      } finally {
        if (epoch.current === token) {
          pending.current = false;
          // Readback, never mutation replay, also observes a concurrent change.
          void reload();
        }
      }
    },
    [address, key, record, reload, storageKey],
  );
  const selected = snapshot.key === key ? snapshot : initial;
  return { value: selected.value, status: selected.status, write, reload };
}
