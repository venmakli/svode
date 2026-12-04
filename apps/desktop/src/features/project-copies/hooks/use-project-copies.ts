import { useEffect } from "react";
import { create } from "zustand";
import { getNativeErrorMessage } from "@/platform/native/errors";
import {
  readProjectCopies,
  updateProjectCopies,
  type ProjectCopiesCatalog,
  type ProjectAddress,
  type CopyMutation,
} from "@/platform/project-copies/copies-api";
import { listenProjectListChanged } from "@/platform/space/space-api";

interface State {
  catalog: ProjectCopiesCatalog | null;
  loaded: boolean;
  error: string | null;
  refresh: () => Promise<void>;
  mutate: (origin: ProjectAddress, mutation: CopyMutation) => Promise<void>;
}
let epoch = 0;
let consumers = 0;
let unlisten: (() => void) | undefined;
let listening = false;
const useCopiesStore = create<State>((set) => ({
  catalog: null,
  loaded: false,
  error: null,
  refresh: async () => {
    const request = ++epoch;
    try {
      const catalog = await readProjectCopies();
      if (request === epoch) set({ catalog, loaded: true, error: null });
    } catch (error) {
      if (request === epoch)
        set({ loaded: true, error: getNativeErrorMessage(error) });
    }
  },
  mutate: async (origin, mutation) => {
    const request = ++epoch;
    const catalog = await updateProjectCopies(origin, mutation);
    if (request === epoch) set({ catalog, loaded: true, error: null });
    // A registry signal may have arrived during the write, and another
    // window may have changed another group. Read the canonical catalog.
    await useCopiesStore.getState().refresh();
  },
}));

const focus = () => void useCopiesStore.getState().refresh();

export function useProjectCopies() {
  useEffect(() => {
    consumers++;
    if (consumers === 1) {
      void useCopiesStore.getState().refresh();
      window.addEventListener("focus", focus);
    }
    if (!listening && !unlisten) {
      listening = true;
      void listenProjectListChanged(
        () => void useCopiesStore.getState().refresh(),
      )
        .then((stop) => {
          listening = false;
          if (consumers) {
            unlisten = stop;
            // Refresh after subscription admission as a registry write may
            // have happened during the initial read.
            void useCopiesStore.getState().refresh();
          } else stop();
        })
        .catch(() => {
          listening = false;
        });
    }
    return () => {
      consumers--;
      if (!consumers) {
        window.removeEventListener("focus", focus);
        unlisten?.();
        unlisten = undefined;
      }
    };
  }, []);
  return useCopiesStore();
}
