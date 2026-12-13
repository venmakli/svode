export type {
  AssetsS3Config,
  AssetsSpaceConfig,
  AssetsStrategy,
  BinaryRoutingConfig,
  GitSpaceConfig,
  LfsDownloadStop,
  LfsMissing,
  LfsSendStop,
  LfsState,
  LfsUnsent,
  LocalConfig,
  SpaceConfig,
  SpaceConfigUnreadable,
  SpaceDefaults,
  SpaceGitType,
  SpaceInfo,
  SpaceRef,
  SpaceStatus,
  TreeNode,
  WindowOpenIntent,
} from "./model/types";
export {
  getRootOpeningEpoch,
  hasPendingRootEntry,
  getSpaceSnapshot,
  getSpaceTreeSyncSnapshot,
  registerRootSpace,
  selectActiveSpaceId,
  selectActiveSpacePath,
  useSpace,
  useSpaceTreeSync,
  type SpacePublicState,
  type SpaceTreeSyncState,
} from "./model/public-space";
export { refreshRootCatalogueOnFailure } from "./model/space-store";
export { useSpaceActions } from "./hooks/use-space-actions";
export { useSpaceNames, type SpaceNameResolver } from "./hooks/use-space-names";
export {
  useContentDeleteConfirmation,
  type ContentDeleteSubject,
} from "./hooks/use-content-delete-confirmation";
export { usePageFolderContents } from "./hooks/use-page-folder-contents";
export { SpaceConfigAlert } from "./ui/space-config-alert";
export { RootSpacesFollower } from "./ui/root-spaces-follower";
/** The registered Spaces of a project, read from its config without opening it. */
export { listChildSpaces as readProjectSpaces } from "./api/space-store-actions";
export { CreateSpaceDialog } from "./ui/create-space-dialog";
export { lfsMissingDescription } from "./ui/lfs-missing-copy";

export { cloneMissingSpace } from "./api/space-actions";
