import { useShallow } from "zustand/shallow";
import { useSpaceStore, type SpaceState } from "./space-store";
export { getRootOpeningEpoch, hasPendingRootEntry } from "./space-store";
import type { SpaceInfo } from "./types";

export type SpacePublicState = Pick<
  SpaceState,
  | "rootSpaces"
  | "rootsLoaded"
  | "rootListError"
  | "retryRootSpaces"
  | "activeRootId"
  | "activeRootDegradedRoute"
  | "activeRootName"
  | "activeRootIcon"
  | "activeRootPath"
  | "spaces"
  | "spacesStatus"
  | "activeSpaceId"
  | "fileTrees"
  | "isLoadingRoots"
  | "explicitHome"
  | "loadRootSpaces"
  | "openRoot"
  | "createRoot"
  | "openRootFolder"
  | "deleteRoot"
  | "loadSpaces"
  | "openSpace"
  | "clearActiveSpace"
  | "patchSpaceMetadata"
  | "goHome"
  | "recheckSpaceConfigs"
>;

export type SpaceTreeSyncState = Pick<
  SpaceState,
  | "fileTrees"
  | "childrenByParentPath"
  | "loadTreeChildren"
  | "handoffTreePath"
  | "beginTreePathMutation"
  | "treePathMutationsSettled"
  | "reloadTreeParent"
  | "reloadTreePathParent"
  | "reloadTreePathParents"
  | "patchPageTreeMeta"
  | "removeTreePath"
>;

function selectPublicState(state: SpaceState): SpacePublicState {
  return {
    rootSpaces: state.rootSpaces,
    rootsLoaded: state.rootsLoaded,
    rootListError: state.rootListError,
    retryRootSpaces: state.retryRootSpaces,
    activeRootId: state.activeRootId,
    activeRootDegradedRoute: state.activeRootDegradedRoute,
    activeRootName: state.activeRootName,
    activeRootIcon: state.activeRootIcon,
    activeRootPath: state.activeRootPath,
    spaces: state.spaces,
    spacesStatus: state.spacesStatus,
    activeSpaceId: state.activeSpaceId,
    fileTrees: state.fileTrees,
    isLoadingRoots: state.isLoadingRoots,
    explicitHome: state.explicitHome,
    loadRootSpaces: state.loadRootSpaces,
    openRoot: state.openRoot,
    createRoot: state.createRoot,
    openRootFolder: state.openRootFolder,
    deleteRoot: state.deleteRoot,
    loadSpaces: state.loadSpaces,
    openSpace: state.openSpace,
    clearActiveSpace: state.clearActiveSpace,
    patchSpaceMetadata: state.patchSpaceMetadata,
    goHome: state.goHome,
    recheckSpaceConfigs: state.recheckSpaceConfigs,
  };
}

function selectTreeSyncState(state: SpaceState): SpaceTreeSyncState {
  return {
    fileTrees: state.fileTrees,
    childrenByParentPath: state.childrenByParentPath,
    loadTreeChildren: state.loadTreeChildren,
    handoffTreePath: state.handoffTreePath,
    beginTreePathMutation: state.beginTreePathMutation,
    treePathMutationsSettled: state.treePathMutationsSettled,
    reloadTreeParent: state.reloadTreeParent,
    reloadTreePathParent: state.reloadTreePathParent,
    reloadTreePathParents: state.reloadTreePathParents,
    patchPageTreeMeta: state.patchPageTreeMeta,
    removeTreePath: state.removeTreePath,
  };
}

export function useSpace(): SpacePublicState;
export function useSpace<T>(selector: (state: SpacePublicState) => T): T;
export function useSpace<T>(
  selector?: (state: SpacePublicState) => T,
): SpacePublicState | T {
  return useSpaceStore(
    useShallow((state) => {
      const publicState = selectPublicState(state);
      return selector ? selector(publicState) : publicState;
    }),
  );
}

export function getSpaceSnapshot(): SpacePublicState {
  return selectPublicState(useSpaceStore.getState());
}

export function useSpaceTreeSync(): SpaceTreeSyncState;
export function useSpaceTreeSync<T>(
  selector: (state: SpaceTreeSyncState) => T,
): T;
export function useSpaceTreeSync<T>(
  selector?: (state: SpaceTreeSyncState) => T,
): SpaceTreeSyncState | T {
  return useSpaceStore(
    useShallow((state) => {
      const treeSyncState = selectTreeSyncState(state);
      return selector ? selector(treeSyncState) : treeSyncState;
    }),
  );
}

export function getSpaceTreeSyncSnapshot(): SpaceTreeSyncState {
  return selectTreeSyncState(useSpaceStore.getState());
}

export function registerRootSpace(space: SpaceInfo): void {
  useSpaceStore.setState((state) => {
    const exists = state.rootSpaces.some((item) => item.id === space.id);
    return {
      rootSpaces: exists
        ? state.rootSpaces.map((item) => (item.id === space.id ? space : item))
        : [...state.rootSpaces, space],
      rootsLoaded: true,
    };
  });
}

export function selectActiveSpaceId(state: SpacePublicState): string | null {
  return state.activeSpaceId ?? state.activeRootId;
}

export function selectActiveSpacePath(state: SpacePublicState): string {
  if (state.activeSpaceId) {
    const space = state.spaces.find((item) => item.id === state.activeSpaceId);
    if (space) return space.path;
  }
  return state.activeRootPath ?? "";
}
