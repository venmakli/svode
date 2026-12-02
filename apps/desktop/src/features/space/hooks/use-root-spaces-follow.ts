import { useEffect } from "react";
import { listenRootSpacesChanged } from "../api/space-store-actions";
import { useSpaceStore } from "../model/space-store";

/**
 * The projects of Home and of the project switcher follow the list of the
 * device when another process or window changes it.
 */
export function useRootSpacesFollow() {
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listenRootSpacesChanged((change) => {
      if (change.kind === "removed")
        useSpaceStore.getState().forgetRoot(change.id);
      if (change.kind === "unbound")
        useSpaceStore.getState().dropSavedBindings(change.ids);
      void useSpaceStore.getState().refreshRootSpaces();
    })
      .then((cleanup) => {
        if (disposed) cleanup();
        else {
          unlisten = cleanup;
          void useSpaceStore.getState().refreshRootSpaces();
        }
      })
      .catch((err) => console.warn("listen projects:changed failed:", err));
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
}
