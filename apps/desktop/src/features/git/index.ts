export type {
  CloneProgress,
  FileGitState,
  FileGitStatus,
  GitAvailability,
  GitCloneProgress,
  GitAuthChallenge,
  GitStatus,
  GitStatusFailure,
  GitRemoteAuthMethod,
  GitRemoteAuthCredentials,
  GitRemoteOperation,
  GitUserPolicy,
  GitUnpushedCommit,
  SyncResult,
  GitConflictFile,
  GitConflictKind,
  GitConflictPlace,
  GitConflictUnclearReason,
  GitFileResolution,
  GitPlaceChoice,
  GitResolutionFinding,
  GitSideChange,
} from "./model/types";
export {
  readGitConflictFile,
  resolveGitConflictFile,
} from "./api/git-conflict-actions";
export {
  useGitConflictKinds,
  type GitConflictKinds,
} from "./hooks/use-git-conflict-kinds";
export { gitConflictKindLabel } from "./ui/git-sync-stop-copy";
export { gitTransferLabel } from "./ui/git-transfer-copy";
export { transferMegabytes } from "./lib/transfer-size";
export {
  lfsMegabytes,
  lfsUnsentDescription,
  lfsUnsentWarning,
} from "./ui/lfs-content-copy";
export {
  conflictEditedSide,
  conflictInPageEditor,
  conflictPartners,
} from "./model/conflict-paths";
export { conflictPageOpener } from "./model/conflict-navigation";
export {
  agentRequests,
  type AgentRequest,
  type AgentRequestPlace,
  type AgentRequests,
} from "./model/agent-request";
export { useAgentRequestAvailability } from "./hooks/use-agent-request-availability";
export { gitBranchErrorMessage } from "./api/git-branch-error";
export { getGitAvailability } from "./api/git-availability-actions";
export { trackSpaceCloneProgress } from "./api/git-clone-progress-actions";
export { getGitStatusSnapshot } from "./api/git-status-actions";
export type {
  GitCredentialTarget,
  GitCredentialPlanDto,
} from "@/platform/git/git-credentials";
export { gitSaveErrorFromError, type GitSaveError } from "./api/git-save-error";
export { gitSaveErrorDescription } from "./ui/git-save-error-copy";
export { dispatchPageSave, hasPageSaveOwner } from "./model/page-save-owner";
export { isGitStatusConfirmed, useGitStore } from "./model/git-store";
export { refreshGitStatus } from "./api/git-status-actions";
export { useGitWatch } from "./hooks/use-git-watch";
export {
  normalizeGitStatusPath,
  isGitStatusPathDescendant,
  containerPathForNodePath,
} from "./model/git-paths";
export { gitStatusFileAt } from "./model/git-status-index";
export { useRepositoryAccess } from "./hooks/use-repository-access";
export { useRepositoryIds } from "./hooks/use-repository-ids";
export {
  useRepositoryAccessPreflight,
  type RepositoryAccessPreflightController,
} from "./hooks/use-repository-access-preflight";
export { repositoryAccessDenialFromError } from "./api/repository-access-api";
export type {
  RepositoryAccessBlocker,
  RepositoryAccessDenial,
  RepositoryAccessPrimaryAction,
  RepositoryAccessReason,
  RepositoryAccessSnapshot,
  RepositoryAccessStatus,
} from "./model/repository-access";
export type { RepositoryAccessView } from "./model/repository-access-owner";
export type {
  RepositoryAccessContinuationPolicy,
  RepositoryAccessRecoveryPlacement,
  RepositoryAccessRequest,
  RepositoryAccessTarget,
  RepositoryAccessTargetView,
} from "./model/repository-access-consumer";
export { repositoryAccessIsEditable } from "./model/repository-access-consumer";
export { repositoryAccessPresentation } from "./ui/repository-access-copy";
export { repositoryBlockerNames } from "./ui/repository-blocker-names";
export {
  gitAuthChallengeFromRemoteUrl,
  isGitAuthRequiredError,
} from "./model/remote-auth";
export { GitRemoteAuthDialog } from "./ui/git-remote-auth-dialog";
export {
  RepositoryAccessInlineRecovery,
  RepositoryAccessPreflightDialog,
  RepositoryAccessPrimaryButton,
  repositoryAccessPrimaryActionLabel,
} from "./ui/repository-access-preflight";
export {
  RepositoryAccessBlockerItems,
  RepositoryAccessDenialItems,
} from "./ui/repository-access-blocker-items";
export {
  RepositoryAccessBadge,
  RepositoryAccessSummary,
} from "./ui/repository-access-summary";
