import { useEffect } from "react";
import { prepareActiveContentDeactivation } from "@/features/artifact";
import {
  completeWindowCloseGuard,
  registerWindowCloseGuard,
} from "@/platform/native/window";

/** Native Close asks this exact renderer's existing guard, not the server. */
export function useWindowCloseGuard() {
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let active: number | null = null;
    void registerWindowCloseGuard(async (attempt) => {
      if (disposed || active === attempt) return;
      active = attempt;
      let allowed = false;
      try {
        allowed = (await prepareActiveContentDeactivation()) !== "blocked";
      } catch (error) {
        console.warn("Window draft guard failed:", error);
      }
      try {
        if (!disposed) await completeWindowCloseGuard(attempt, allowed);
      } finally {
        if (active === attempt) active = null;
      }
    })
      .then((cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      })
      .catch((error) => console.warn("Window close guard unavailable:", error));
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
}
