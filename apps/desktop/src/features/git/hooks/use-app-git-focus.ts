import { listenPublicationOutcomes } from "../api/git-publication-actions";
import { listenGitOperationOutcomes } from "../api/git-operation-events";
import { listenAutoVersionOutcomes } from "../api/git-auto-version-actions";
import { listenGitTransfers } from "../api/git-transfer-events";
import { useEffect, useRef } from "react";
import {
  getSpaceSnapshot,
  useSpace,
  selectActiveSpacePath,
} from "@/features/space";
import {
  refreshGitOnWindowFocus,
  syncGitOnActiveSpaceOpen,
} from "../api/git-focus-actions";

/**
 * App-level git hooks that run once for the currently-active space; the
 * sync rhythm decides what each action does (Stage 11 1.E):
 *  - opening the Space, also at start, checks incoming when sync is on;
 *  - window `focus` checks incoming, or fetches the counters with sync off.
 *
 * Hoisted here so sidebars rendering N space rows don't multiply the
 * number of actions on startup and focus.
 */
export function useAppGitFocus() {
  const activePath = useSpace((s) => selectActiveSpacePath(s));
  const projectPath = useSpace((s) => s.activeRootPath);
  const monitoring = useRef<Promise<void> | undefined>(undefined);
  const operations = useRef(
    new Map<string, ReturnType<typeof listenGitOperationOutcomes>>(),
  );
  useEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    const observers = operations.current;
    const outcome =
      observers.get(projectPath) ??
      listenGitOperationOutcomes(projectPath, () =>
        observers.delete(projectPath),
      );
    observers.set(projectPath, outcome);
    outcome.retain();

    const stops: (() => void)[] = [];
    const listeners = [
      listenPublicationOutcomes,
      listenAutoVersionOutcomes,
      listenGitTransfers,
    ];
    monitoring.current = Promise.all([
      outcome.ready.catch((error: unknown) => {
        console.warn("Failed to monitor Git operations:", error);
      }),
      ...listeners.map((listen) =>
        listen(projectPath)
          .then((unlisten) => {
            if (disposed) unlisten();
            else stops.push(unlisten);
          })
          .catch((error: unknown) => {
            console.warn("Failed to monitor Git operations:", error);
          }),
      ),
    ]).then(() => {});
    return () => {
      disposed = true;
      monitoring.current = undefined;
      outcome.release();
      for (const stop of stops) stop();
    };
  }, [projectPath]);

  // Opening the active Space is an action of the rhythm.
  useEffect(() => {
    if (!activePath) return;
    let active = true;
    void Promise.resolve(monitoring.current).then(() => {
      if (active) void syncGitOnActiveSpaceOpen(activePath);
    });
    return () => {
      active = false;
    };
  }, [activePath, projectPath]);

  // Single window-focus listener for the active space.
  useEffect(() => {
    let active = true;
    const onFocus = async () => {
      const ready = monitoring.current;
      await ready;
      if (!active || monitoring.current !== ready) return;
      const path = selectActiveSpacePath(getSpaceSnapshot());
      if (!path) return;
      await refreshGitOnWindowFocus(path);
    };
    window.addEventListener("focus", onFocus);
    return () => {
      active = false;
      window.removeEventListener("focus", onFocus);
    };
  }, []);
}
