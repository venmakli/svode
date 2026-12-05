export { getDirectoryPresentationKind } from "./model/presentation";
export {
  closeActiveContent,
  getActiveContentPath,
  getActiveContentSelection,
  getActiveContentSpaceId,
  openArtifact,
  openScopeOwner,
  retargetActiveContent,
  retargetActiveContentInside,
  retargetActiveOwnerInside,
  setActiveContentShown,
} from "./api/selection-actions";
export {
  useActiveContentSelection,
  useActiveContentOpenedFromSidebar,
  useActiveContentPath,
  useActiveContentShown,
  useActiveContentSpaceId,
  useCloseActiveContent,
  useOpenArtifact,
  useOpenScopeOwner,
  useRetargetActiveContent,
} from "./hooks/use-artifact-selection";
export {
  changeActiveContentProject,
  inferArtifactSourceShape,
  normalizeArtifactTargetPath,
  selectedContentPath,
  selectedContentSpaceId,
} from "./model/selection-store";
export {
  beginContentQuitHold,
  contentQuitToken,
  isContentQuitHeld,
  requireContentDraftEditable,
  registerQuitDraftOwner,
  isActiveContentAwaitingDecision,
  markActiveContentAwaitingDecision,
  registerActiveContentDeactivation,
} from "./model/active-surface-deactivation";
export {
  ArtifactSurfaceTransitionSession,
  resolveArtifactSurfaceHost,
} from "./model/surface-host";
export type {
  ArtifactSurfaceAvailability,
  ArtifactSurfaceContribution,
  ArtifactSurfaceRole,
  ArtifactSurfaceTransitionResult,
  ArtifactSurfaceTransitionStep,
  ResolvedArtifactSurfaceHost,
} from "./model/surface-host";
export type {
  ActiveArtifactOpenRequest,
  ActiveContentSelection,
  ActiveContentSelectionSnapshot,
  ActiveScopeOwnerRequest,
  ArtifactKind,
  ArtifactOpenIntent,
  ArtifactOpenTarget,
  ArtifactRegistryKind,
  ArtifactSourceShape,
  ContentPathRetarget,
  ContentRevealRequest,
  OpenArtifactOptions,
  OpenScopeOwnerOptions,
  ScopeOwnerTarget,
} from "./model/types";

export {
  registerSupplementalContentDeactivation,
  prepareActiveContentDeactivation,
} from "./model/active-surface-deactivation";

export { useContentQuitHeld } from "./hooks/use-content-quit-held";
