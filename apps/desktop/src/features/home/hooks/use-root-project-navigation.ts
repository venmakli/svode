import { useCallback, useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import { useSpace, useSpaceActions } from "@/features/space";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { isRemoteProjectKey } from "../model/home-projects";

interface UseRootProjectNavigationInput {
  beforeRootOpen?: () => Promise<boolean>;
  onRootOpened?: () => void;
}

export function useRootProjectNavigation({
  beforeRootOpen,
  onRootOpened,
}: UseRootProjectNavigationInput = {}) {
  const navigate = useNavigate();
  const [remoteCopy, setRemoteCopy] = useState<string | null>(null);
  const activeRootId = useSpace((state) => state.activeRootId);
  const loadRootSpaces = useSpace((state) => state.loadRootSpaces);
  const { status } = useProjectConnection(
    activeRootId && isRemoteProjectKey(activeRootId) ? activeRootId : null,
  );
  const activeRemoteAvailable = projectRuntimeAvailable(status);
  const { getWindowOpenIntent, openRoot, openRootWindow } = useSpaceActions();

  const enterRoot = useCallback(() => {
    onRootOpened?.();
    navigate({ to: "/space" });
  }, [navigate, onRootOpened]);

  const openProjectInCurrentWindow = useCallback(
    async (id: string) => {
      if (await openRoot(id)) {
        enterRoot();
        return true;
      }
      return false;
    },
    [enterRoot, openRoot],
  );

  // A project of another window goes there past this window's guards.
  const openProject = useCallback(
    async (id: string, { otherWindow = false } = {}) => {
      const intent = await getWindowOpenIntent();
      const remote = isRemoteProjectKey(id);
      if (remote && (id !== activeRootId || !activeRemoteAvailable)) {
        if (otherWindow) {
          await openRootWindow(id);
          return true;
        }
        // Recovery of this very copy must keep its open content and draft.
        if (id !== activeRootId && beforeRootOpen && !(await beforeRootOpen()))
          return false;
        setRemoteCopy(id);
        return true;
      }
      if (!activeRootId || intent?.kind === "home") {
        // The active project of Home enters its Space as it is: no guard,
        // the main area object stays.
        if (id === activeRootId) {
          if (await openRoot(id)) navigate({ to: "/space" });
          else if (remote) setRemoteCopy(id);
          return true;
        }
        if (!otherWindow && beforeRootOpen && !(await beforeRootOpen())) {
          return false;
        }
        await openProjectInCurrentWindow(id);
        return true;
      }
      await openRootWindow(id);
      return true;
    },
    [
      activeRootId,
      activeRemoteAvailable,
      beforeRootOpen,
      getWindowOpenIntent,
      navigate,
      openProjectInCurrentWindow,
      openRoot,
      openRootWindow,
    ],
  );

  // A window opens in its own view; the first window of a launch gets the
  // last view from Desktop.
  const openLastProject = useCallback(async () => {
    const intent = await getWindowOpenIntent();
    if (intent?.kind !== "project") return false;
    return openProjectInCurrentWindow(intent.projectId);
  }, [getWindowOpenIntent, openProjectInCurrentWindow]);

  const closeRemoteCopy = useCallback(() => setRemoteCopy(null), []);
  const openPreparedRemoteCopy = useCallback(
    async (key: string) => {
      // Settings may prepare a new copy directly, without the Home dialog.
      // Recovery of the current copy keeps the content and scoped draft.
      if (key === activeRootId) {
        const opened = await openRoot(key);
        if (opened) navigate({ to: "/space" });
        setRemoteCopy(null);
        return opened;
      }
      if (remoteCopy !== key && beforeRootOpen && !(await beforeRootOpen()))
        return false;
      await loadRootSpaces();
      const opened = await openProjectInCurrentWindow(key);
      setRemoteCopy(null);
      return opened;
    },
    [
      activeRootId,
      beforeRootOpen,
      loadRootSpaces,
      navigate,
      openProjectInCurrentWindow,
      openRoot,
      remoteCopy,
    ],
  );

  const openPreparedProvision = useCallback(
    async (key: string) => {
      if (beforeRootOpen && !(await beforeRootOpen())) return false;
      return openProjectInCurrentWindow(key);
    },
    [beforeRootOpen, openProjectInCurrentWindow],
  );

  return {
    openPreparedProvision,
    remoteCopy,
    closeRemoteCopy,
    openPreparedRemoteCopy,
    openLastProject,
    openProject,
  };
}
