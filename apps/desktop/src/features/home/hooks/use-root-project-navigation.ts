import { useCallback, useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import { useSpace, useSpaceActions } from "@/features/space";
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
      if (isRemoteProjectKey(id) && id !== activeRootId) {
        if (otherWindow) {
          await openRootWindow(id);
          return true;
        }
        if (beforeRootOpen && !(await beforeRootOpen())) return false;
        setRemoteCopy(id);
        return true;
      }
      if (!activeRootId || intent?.kind === "home") {
        // The active project of Home enters its Space as it is: no guard,
        // the main area object stays.
        if (id === activeRootId) {
          if (await openRoot(id)) navigate({ to: "/space" });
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
      const opened = await openProjectInCurrentWindow(key);
      setRemoteCopy(null);
      return opened;
    },
    [openProjectInCurrentWindow],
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
