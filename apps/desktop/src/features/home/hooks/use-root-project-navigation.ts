import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import {
  getRootOpeningEpoch,
  getSpaceSnapshot,
  useSpace,
  useSpaceActions,
} from "@/features/space";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { isRemoteProjectKey } from "../model/home-projects";

interface UseRootProjectNavigationInput {
  beforeRootOpen?: () => Promise<boolean>;
  onRootOpened?: () => void;
  validateLinkedCopy?: (
    groupId: string,
    origin: string,
    target: string,
  ) => Promise<boolean>;
}

export function useRootProjectNavigation({
  beforeRootOpen,
  onRootOpened,
  validateLinkedCopy,
}: UseRootProjectNavigationInput = {}) {
  const navigate = useNavigate();
  const [remoteCopy, setRemoteCopy] = useState<string | null>(null);
  const copyIntent = useRef<{
    origin: string;
    target: string;
    opening: number;
    groupId: string;
  } | null>(null);
  const [linkedCopyIntent, setLinkedCopyIntent] =
    useState<typeof copyIntent.current>(null);
  useLayoutEffect(
    () => () => {
      copyIntent.current = null;
    },
    [],
  );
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
    async (id: string, beforeEnter?: () => Promise<boolean>) => {
      if (await openRoot(id, beforeEnter)) {
        enterRoot();
        return true;
      }
      return false;
    },
    [enterRoot, openRoot],
  );

  /** A linked-copy choice explicitly changes this window, unlike choosing
   * another independent project in the project menu. The original window
   * stays admitted until the destination has opened. */
  const switchCopyInCurrentWindow = useCallback(
    async (id: string, groupId: string, origin: string) => {
      if (
        getSpaceSnapshot().activeRootId !== origin ||
        origin === id ||
        copyIntent.current
      )
        return false;
      const intent = {
        origin,
        target: id,
        groupId,
        opening: getRootOpeningEpoch(),
      };
      copyIntent.current = intent;
      const stillCurrent = () =>
        copyIntent.current === intent &&
        getSpaceSnapshot().activeRootId === origin &&
        getRootOpeningEpoch() === intent.opening;
      let retained = false;
      try {
        if (
          (beforeRootOpen && !(await beforeRootOpen())) ||
          !stillCurrent() ||
          !validateLinkedCopy ||
          !(await validateLinkedCopy(groupId, origin, id)) ||
          !stillCurrent()
        )
          return false;
        if (isRemoteProjectKey(id)) {
          retained = true;
          setLinkedCopyIntent(intent);
          return true;
        }
        return await openProjectInCurrentWindow(id, async () => {
          return (
            stillCurrent() &&
            !!validateLinkedCopy &&
            (await validateLinkedCopy(groupId, origin, id)) &&
            stillCurrent()
          );
        });
      } finally {
        if (!retained) {
          if (copyIntent.current === intent) copyIntent.current = null;
        }
      }
    },
    [beforeRootOpen, openProjectInCurrentWindow, validateLinkedCopy],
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

  const closeLinkedCopy = useCallback(() => {
    if (copyIntent.current !== linkedCopyIntent) return;
    copyIntent.current = null;
    setLinkedCopyIntent(null);
  }, [linkedCopyIntent]);

  const openPreparedLinkedCopy = useCallback(
    async (key: string) => {
      const intent = linkedCopyIntent;
      if (!intent || copyIntent.current !== intent || key !== intent.target)
        return false;
      const stillCurrent = () =>
        copyIntent.current === intent &&
        getSpaceSnapshot().activeRootId === intent.origin &&
        getRootOpeningEpoch() === intent.opening;
      try {
        if (
          !stillCurrent() ||
          (beforeRootOpen && !(await beforeRootOpen())) ||
          !stillCurrent()
        )
          return false;
        await loadRootSpaces();
        if (
          !stillCurrent() ||
          !validateLinkedCopy ||
          !(await validateLinkedCopy(
            intent.groupId,
            intent.origin,
            intent.target,
          )) ||
          !stillCurrent()
        )
          return false;
        return await openProjectInCurrentWindow(key, async () => {
          return (
            stillCurrent() &&
            !!validateLinkedCopy &&
            (await validateLinkedCopy(
              intent.groupId,
              intent.origin,
              intent.target,
            )) &&
            stillCurrent()
          );
        });
      } finally {
        closeLinkedCopy();
      }
    },
    [
      beforeRootOpen,
      closeLinkedCopy,
      linkedCopyIntent,
      loadRootSpaces,
      validateLinkedCopy,
      openProjectInCurrentWindow,
    ],
  );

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
    switchCopyInCurrentWindow,
    linkedCopy: linkedCopyIntent?.target ?? null,
    closeLinkedCopy,
    openPreparedLinkedCopy,
    remoteCopy,
    closeRemoteCopy,
    openPreparedRemoteCopy,
    openLastProject,
    openProject,
  };
}
