import {
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useStore } from "zustand";
import {
  forgetNavigationItems,
  keepNavigationItem,
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
  listenNavigationChanged,
  pinNavigationItem,
  readNavigationState,
  retitleNavigationItem,
  unkeepNavigationItems,
  unpinNavigationItems,
} from "../api/navigation";
import {
  createNavigationStore,
  type NavigationStateApi,
  type NavigationStore,
  type NavigationStoreState,
} from "../model/navigation-store";
import { NavigationStoreContext } from "./navigation-store-context";

/** File events come in bursts; one read resolves them all. */
const SOURCE_CHANGE_DEBOUNCE_MS = 400;

const navigationApi: NavigationStateApi = {
  read: readNavigationState,
  pin: pinNavigationItem,
  keep: keepNavigationItem,
  unpin: unpinNavigationItems,
  unkeep: unkeepNavigationItems,
  forget: forgetNavigationItems,
  retitle: retitleNavigationItem,
};

const savedNavigationApi: NavigationStateApi = {
  read: (projectPath) => readNavigationState(projectPath, true),
  pin: (projectPath, item) => pinNavigationItem(projectPath, item, true),
  keep: (projectPath, item, before) =>
    keepNavigationItem(projectPath, item, before, true),
  unpin: (projectPath, keys) => unpinNavigationItems(projectPath, keys, true),
  unkeep: (projectPath, keys) => unkeepNavigationItems(projectPath, keys, true),
  forget: (projectPath, keys) => forgetNavigationItems(projectPath, keys, true),
  retitle: (projectPath, item) =>
    retitleNavigationItem(projectPath, item, true),
};

const navigationStore = createNavigationStore(navigationApi);

function useNavigationProject(
  store: NavigationStore,
  projectPath: string | null,
  scope?: string,
) {
  useLayoutEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const ready = listenNavigationChanged(projectPath, () => {
      if (!disposed && document.visibilityState === "visible") {
        void store.getState().refresh("changed");
      }
    }).then(
      (stop) => {
        if (disposed) stop();
        else unlisten = stop;
      },
      (error: unknown) => {
        if (!disposed)
          console.warn("Failed to follow navigation changes:", error);
      },
    );
    store.getState().setProject(projectPath, ready, scope);
    return () => {
      disposed = true;
      unlisten?.();
      store.getState().setProject(null);
    };
  }, [store, projectPath, scope]);
}

/**
 * Binds the navigation state to the open project and reads it again when
 * the sources of pinned and kept targets may have changed: Desktop moved pins, files
 * changed, the registered Spaces changed (`spacesKey`), or the window came
 * back to the foreground. Mount once in app composition.
 */
export function useNavigationStateLifecycle(
  projectPath: string | null,
  spacesKey: string,
  scope?: string,
) {
  useNavigationProject(navigationStore, projectPath, scope);

  // Binding the project already starts its first read after interest is ready.
  const previous = useRef({ projectPath, scope, spacesKey });
  useEffect(() => {
    const before = previous.current;
    previous.current = { projectPath, scope, spacesKey };
    if (
      projectPath &&
      before.projectPath === projectPath &&
      before.scope === scope &&
      before.spacesKey !== spacesKey
    ) {
      void navigationStore.getState().refresh("changed");
    }
  }, [projectPath, scope, spacesKey]);

  useEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refreshSoon = () => {
      if (disposed) return;
      clearTimeout(timer);
      timer = setTimeout(() => {
        void navigationStore.getState().refresh("changed");
      }, SOURCE_CHANGE_DEBOUNCE_MS);
    };
    const refreshNow = () => {
      if (document.visibilityState === "visible") {
        void navigationStore.getState().refresh();
      }
    };
    const subscriptions = [
      listenFileCreated(refreshSoon),
      listenFileChanged(refreshSoon),
      listenFileDeleted(refreshSoon),
    ];
    document.addEventListener("visibilitychange", refreshNow);
    window.addEventListener("focus", refreshNow);
    return () => {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", refreshNow);
      window.removeEventListener("focus", refreshNow);
      for (const subscription of subscriptions) {
        void subscription.then((unlisten) => unlisten()).catch(() => {});
      }
    };
  }, [projectPath]);
}

/**
 * The navigation state of a project other than the open one, through the
 * same Desktop owner. It follows project navigation changes without
 * acquiring file watchers for an inactive project.
 */
export function useProjectNavigationStore(
  projectPath: string,
  saved?: { scope: string; denied: () => void },
): NavigationStore {
  const [store] = useState(() =>
    createNavigationStore(savedNavigationApi, saved),
  );
  useNavigationProject(store, projectPath);
  return store;
}

/** The open project's state, or the one a `NavigationStoreProvider` binds. */
export function useNavigationState<T>(
  selector: (state: NavigationStoreState) => T,
): T {
  const binding = useContext(NavigationStoreContext);
  const fallback = binding?.fallback;
  return useStore(binding?.store ?? navigationStore, (state) =>
    selector(
      fallback && (!binding.store || !state.loaded)
        ? { ...state, pinned: fallback.pinned, kept: fallback.kept }
        : state,
    ),
  );
}

export function getNavigationState(): NavigationStoreState {
  return navigationStore.getState();
}
