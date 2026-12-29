import isEqual from "lodash/isEqual.js";
import { coalesceRefresh } from "@/shared/lib/coalesce-refresh";
import { createStore, type StoreApi } from "zustand/vanilla";
import { savedProjectAccessDenied } from "@/platform/runtime/saved-project-error";
import type { NavigationStateDto } from "../api/navigation";
import {
  navigationKeyId,
  type NavigationItem,
  type NavigationKey,
  type NavigationResolvedItem,
} from "./keys";
import { nowKeepPlace } from "./now-order";

/** Desktop navigation state commands the store depends on. */
export interface NavigationStateApi {
  read: (projectPath: string) => Promise<NavigationStateDto>;
  pin: (
    projectPath: string,
    item: NavigationItem,
  ) => Promise<NavigationStateDto>;
  /** Keeps before the kept item `before`, or last without it. */
  keep: (
    projectPath: string,
    item: NavigationItem,
    before: NavigationKey | null,
  ) => Promise<NavigationStateDto>;
  unpin: (
    projectPath: string,
    keys: NavigationKey[],
  ) => Promise<NavigationStateDto>;
  unkeep: (
    projectPath: string,
    keys: NavigationKey[],
  ) => Promise<NavigationStateDto>;
  forget: (
    projectPath: string,
    keys: NavigationKey[],
  ) => Promise<NavigationStateDto>;
  retitle: (
    projectPath: string,
    item: NavigationItem,
  ) => Promise<NavigationStateDto>;
}

export interface NavigationStoreState {
  projectPath: string | null;
  scope?: string;
  denied?: boolean;
  /** Pinned objects in pin order, as their sources were last read. */
  pinned: NavigationResolvedItem[];
  /** Objects kept in Now in keep order; never also pinned. */
  kept: NavigationResolvedItem[];
  loaded: boolean;
  /** The last read failed; the state read before stays shown. */
  failed: boolean;
  /** Grows with every applied answer: Desktop resolved the sources again. */
  revision: number;
  /** Key ids with a pin, keep or removal in flight. */
  pendingKeyIds: ReadonlySet<string>;

  setProject: (
    projectPath: string | null,
    interestReady?: Promise<void>,
    scope?: string,
  ) => void;
  /** Reads the state again; Desktop resolves the targets against their sources. */
  refresh: (reason?: "changed") => Promise<void>;
  pin: (item: NavigationItem) => Promise<void>;
  unpin: (key: NavigationKey) => Promise<void>;
  /**
   * Keeps the object in Now; a pinned object stays pinned. A row Now shows
   * keeps its place there, any other object comes last.
   */
  keep: (item: NavigationItem) => Promise<void>;
  /**
   * Keeps a row that ended in its place, unless a fresh read shows its
   * object pinned or kept by any of `ids` (DF-210 R1): Desktop may have
   * kept it since this window read the state, as at a Routine launch, and
   * a keep from a window would make that row forget its Routine or keep
   * the session twice (R4).
   */
  keepEnded: (item: NavigationItem, ids: readonly string[]) => Promise<void>;
  /** Removes the objects from Now. */
  unkeep: (keys: NavigationKey[]) => Promise<void>;
  /** Drops targets whose absence a successful read of their source confirmed. */
  forget: (keys: NavigationKey[]) => Promise<void>;
  /** Refreshes the last known title of a pinned or kept object. */
  retitle: (item: NavigationItem) => Promise<void>;
}

export type NavigationStore = StoreApi<NavigationStoreState>;

// Only unsettled commands survive a role change or row unmount. A remount
// reconciles with the owner once those commands settle, without replay.
const pendingWrites = new Map<string, Map<string, Promise<void>>>();

const EMPTY_SET: ReadonlySet<string> = new Set();

/**
 * Frontend view of the project navigation state owned by Desktop. Every
 * change is a backend operation whose answer is the whole state; a later
 * answer never gives way to an earlier one.
 */
export function createNavigationStore(
  api: NavigationStateApi,
  saved?: { scope: string; denied: () => void },
): NavigationStore {
  let generation = 0;
  let requested = 0;
  let applied = 0;
  let interestReady: Promise<void> | undefined;

  return createStore<NavigationStoreState>((set, get) => {
    function current(token: number, projectPath: string) {
      return token === generation && get().projectPath === projectPath;
    }

    async function run(
      operation: (projectPath: string) => Promise<NavigationStateDto>,
      keyIds: string[] = [],
      valid: () => boolean = () => true,
    ) {
      const projectPath = get().projectPath;
      if (!projectPath) return;
      const scope = get().scope;
      const pending = scope ? pendingWrites.get(scope) : undefined;
      if (pending && keyIds.some((id) => pending.has(id))) return;
      const token = generation;
      const request = ++requested;
      let finish: (() => void) | undefined;
      const gate =
        scope && keyIds.length
          ? new Promise<void>((resolve) => {
              finish = resolve;
            })
          : null;
      if (scope && gate) {
        const writes = pending ?? new Map<string, Promise<void>>();
        pendingWrites.set(scope, writes);
        for (const key of keyIds) writes.set(key, gate);
      }
      setPending(keyIds, true);
      try {
        if (!gate && pending) await Promise.all(pending.values());
        if (interestReady) await interestReady;
        if (!current(token, projectPath) || !valid()) return;
        const state = await operation(projectPath);
        if (current(token, projectPath) && request > applied && valid()) {
          applied = request;
          set({
            pinned:
              saved && isEqual(get().pinned, state.pinned)
                ? get().pinned
                : state.pinned,
            kept:
              saved && isEqual(get().kept, state.kept)
                ? get().kept
                : state.kept,
            loaded: true,
            denied: false,
            failed: false,
            revision: get().revision + 1,
          });
        }
      } catch (error) {
        if (scope && current(token, projectPath) && request > applied) {
          if (savedProjectAccessDenied(error)) {
            applied = request;
            set({ denied: true, loaded: false, pinned: [], kept: [] });
            saved?.denied();
          } else if (gate) void get().refresh("changed");
        }
        throw error;
      } finally {
        if (scope && gate) {
          const writes = pendingWrites.get(scope);
          for (const id of keyIds) writes?.delete(id);
          if (!writes?.size) pendingWrites.delete(scope);
          finish?.();
        }
        if (current(token, projectPath)) setPending(keyIds, false);
      }
    }

    const reads = coalesceRefresh(async (valid) => {
      try {
        await run(api.read, [], valid);
      } catch (error) {
        console.error("Failed to read navigation state:", error);
        if (valid()) set({ failed: true });
      }
    });

    function setPending(keyIds: string[], pending: boolean) {
      if (keyIds.length === 0) return;
      const next = new Set(get().pendingKeyIds);
      for (const id of keyIds) {
        if (pending) next.add(id);
        else next.delete(id);
      }
      set({ pendingKeyIds: next });
    }

    // The stored key is the one removed: it may record an older form of the
    // same artifact.
    function storedKeys(
      items: readonly NavigationResolvedItem[],
      keys: readonly NavigationKey[],
    ): NavigationKey[] {
      return keys.map((key) => {
        const id = navigationKeyId(key);
        return (
          items.find((item) => navigationKeyId(item.key) === id)?.key ?? key
        );
      });
    }

    return {
      projectPath: null,
      pinned: [],
      kept: [],
      loaded: false,
      failed: false,
      revision: 0,
      pendingKeyIds: EMPTY_SET,

      setProject: (projectPath, ready, scope = saved?.scope) => {
        if (projectPath === get().projectPath && scope === get().scope) return;
        reads.cancel();
        generation += 1;
        applied = requested;
        interestReady = ready;
        set({
          projectPath,
          scope,
          denied: false,
          pinned: [],
          kept: [],
          loaded: false,
          failed: false,
          pendingKeyIds: EMPTY_SET,
        });
        if (!projectPath) return;
        const pending = scope && pendingWrites.get(scope);
        if (pending) {
          const token = generation;
          for (const [id, done] of pending) {
            setPending([id], true);
            void done.then(() => {
              if (current(token, projectPath)) setPending([id], false);
            });
          }
        }
        void get().refresh();
      },

      refresh: (reason) =>
        reason === "changed" ? reads.invalidate() : reads.refresh(),

      pin: (item) =>
        run(
          (projectPath) => api.pin(projectPath, item),
          [navigationKeyId(item.key)],
        ),

      unpin: (key) => {
        const stored = storedKeys(get().pinned, [key]);
        return run(
          (projectPath) => api.unpin(projectPath, stored),
          [navigationKeyId(key)],
        );
      },

      keep: (item) =>
        run(
          (projectPath) =>
            api.keep(
              projectPath,
              item,
              nowKeepPlace(projectPath, item.key, get().kept),
            ),
          [navigationKeyId(item.key)],
        ),

      keepEnded: (item, ids) =>
        run(
          async (projectPath) => {
            const state = await api.read(projectPath);
            const listed = [...state.pinned, ...state.kept].some((current) =>
              ids.includes(navigationKeyId(current.key)),
            );
            return listed
              ? state
              : api.keep(
                  projectPath,
                  item,
                  nowKeepPlace(projectPath, item.key, state.kept),
                );
          },
          [navigationKeyId(item.key)],
        ),

      unkeep: (keys) => {
        if (keys.length === 0) return Promise.resolve();
        const stored = storedKeys(get().kept, keys);
        return run(
          (projectPath) => api.unkeep(projectPath, stored),
          keys.map(navigationKeyId),
        );
      },

      retitle: (item) => run((projectPath) => api.retitle(projectPath, item)),

      forget: async (keys) => {
        if (keys.length === 0) return;
        await run((projectPath) => api.forget(projectPath, keys)).catch(
          (error: unknown) => {
            console.error("Failed to forget navigation items:", error);
          },
        );
      },
    };
  });
}
