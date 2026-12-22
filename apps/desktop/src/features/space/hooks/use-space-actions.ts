import { useCallback } from "react";
import * as spaceNotifications from "../effects/space-notifications";
import { openScopeHomeSelection } from "../effects/space-selection";
import { projectOpenFailureMessage } from "../api/space-store-actions";
import { useSpaceStore } from "../model";
import type {
  ProjectWindowRequest,
  RootEntry,
  SpaceGitType,
  SpaceInfo,
} from "../model";

export function useSpaceActions() {
  const openRootAction = useSpaceStore((state) => state.openRoot);
  const activateHomeRootAction = useSpaceStore(
    (state) => state.activateHomeRoot,
  );
  const openRootWindowAction = useSpaceStore((state) => state.openRootWindow);
  const getWindowOpenIntentAction = useSpaceStore(
    (state) => state.getWindowOpenIntent,
  );
  const createRootAction = useSpaceStore((state) => state.createRoot);
  const deleteRootAction = useSpaceStore((state) => state.deleteRoot);
  const createSpaceAction = useSpaceStore((state) => state.createSpace);
  const deleteSpaceAction = useSpaceStore((state) => state.deleteSpace);
  const createPageAction = useSpaceStore((state) => state.createPage);

  const selectRootHome = useCallback((rootId: string) => {
    openScopeHomeSelection(rootId);
  }, []);

  // The active project keeps the main area object; another one opens on
  // its home page. A project of another window is no failure.
  const openRoot = useCallback(
    async (
      id: string,
      beforeEnter?: () => Promise<boolean>,
    ): Promise<boolean> => {
      const wasActive = useSpaceStore.getState().activeRootId === id;
      const entry = spaceNotifications.reportRootEntry(
        await openRootAction(id, beforeEnter),
      );
      if (entry === "opened" && !wasActive) selectRootHome(id);
      return entry === "opened";
    },
    [openRootAction, selectRootHome],
  );

  const activateHomeRoot = useCallback(
    async (id: string, request: ProjectWindowRequest): Promise<RootEntry> => {
      return spaceNotifications.reportRootEntry(
        await activateHomeRootAction(id, request),
      );
    },
    [activateHomeRootAction],
  );

  const openRootWindow = useCallback(
    async (id: string): Promise<boolean> => {
      try {
        await openRootWindowAction(id);
        return true;
      } catch (error) {
        console.error("Failed to open project window:", error);
        const failureMessage = projectOpenFailureMessage(error);
        spaceNotifications.reportRootEntry(
          failureMessage ? { failureMessage } : "failed",
        );
        return false;
      }
    },
    [openRootWindowAction],
  );

  const getWindowOpenIntent = useCallback(
    () => getWindowOpenIntentAction(),
    [getWindowOpenIntentAction],
  );

  const createRoot = useCallback(
    async (
      name: string,
      icon: string,
      description: string | undefined,
      path: string,
    ): Promise<SpaceInfo> => {
      const space = await createRootAction(name, icon, description, path);
      spaceNotifications.notifyProjectCreated();
      return space;
    },
    [createRootAction],
  );

  const deleteRoot = useCallback(
    async (
      id: string,
      deleteFiles?: boolean,
      checkOnly?: boolean,
    ): Promise<void> => {
      await deleteRootAction(id, deleteFiles, checkOnly);
      spaceNotifications.notifyProjectDeleted();
    },
    [deleteRootAction],
  );

  const createSpace = useCallback(
    async (
      parentPath: string,
      name: string,
      icon: string,
      folderName: string,
      gitType: SpaceGitType,
    ): Promise<SpaceInfo> => {
      const space = await createSpaceAction(
        parentPath,
        name,
        icon,
        folderName,
        gitType,
      );
      try {
        await useSpaceStore.getState().openSpace(space.id);
        openScopeHomeSelection(space.id);
      } catch {
        spaceNotifications.notifyCreatedSpaceOpenFailure();
        return space;
      }
      spaceNotifications.notifySpaceCreated();
      return space;
    },
    [createSpaceAction],
  );

  const deleteSpace = useCallback(
    async (
      parentPath: string,
      spaceId: string,
      deleteFiles?: boolean,
    ): Promise<void> => {
      await deleteSpaceAction(parentPath, spaceId, deleteFiles);
      spaceNotifications.notifySpaceDeleted();
    },
    [deleteSpaceAction],
  );

  const createPage = useCallback(
    async (spacePath: string, title: string) => {
      const page = await createPageAction(spacePath, title);
      if (page) {
        spaceNotifications.notifyPageCreated();
      } else {
        spaceNotifications.notifySpaceError();
      }
      return page;
    },
    [createPageAction],
  );

  return {
    activateHomeRoot,
    createPage,
    createRoot,
    createSpace,
    deleteRoot,
    deleteSpace,
    getWindowOpenIntent,
    openRoot,
    openRootWindow,
  };
}
