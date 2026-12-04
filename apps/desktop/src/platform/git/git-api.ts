import { invokeRuntime, openRuntimeStream } from "@/platform/runtime/client";
import {
  listenScopedSignal,
  listenSpaceWatchSignal,
  runtimeSignalConnection,
  type ProjectGitSignal,
} from "@/platform/runtime/signals";
import type {
  GitConflictFileDto,
  GitFileResolutionDto,
  GitPathConflictDto,
  GitUncommittedGroupsDto,
  PageMergeDecisionDto,
  PageMergeDto,
  PageMergeResultDto,
  PublicationStatusDto,
  GitAvailabilityDto,
  GitStatusDto,
  GitTransferEventDto,
  GitUserPolicyDto,
  SpacesPublicationDto,
  SyncResultDto,
  UnpushedCommitDto,
} from "./git-types";
import type { SpaceGitTypeDto } from "@/platform/space/space-types";
import { rethrowGitSaveError } from "./save-errors";

export interface GetSpaceGitTypeInputDto extends Record<string, unknown> {
  projectPath: string;
  spacePath: string;
}

export interface GetGitSubmoduleUrlInputDto extends Record<string, unknown> {
  projectPath: string;
  spaceFolder: string;
}

export interface SetGitRemoteInputDto extends Record<string, unknown> {
  spacePath: string;
  url: string;
  projectPath?: string | null;
  spaceId?: string | null;
}

export type GitTrackedRemoteReconciliationStatusDto =
  | "not_required"
  | "updated"
  | "pending_repository_access"
  | "failed";

export interface GitTrackedRemoteReconciliationDto {
  status: GitTrackedRemoteReconciliationStatusDto;
  repositoryId?: string;
  accessStatus?: string;
  accessReason?: string;
  message?: string;
}

export interface GitSetRemoteResultDto {
  localRemoteUpdated: boolean;
  trackedReconciliation: GitTrackedRemoteReconciliationDto;
}

export interface GitCommittedEventDto {
  spacePath: string;
}

export function checkGitAvailability(): Promise<GitAvailabilityDto> {
  return invokeRuntime<GitAvailabilityDto>("git_check_availability");
}

export function getGitStatus(
  spacePath: string,
  remoteCounts = false,
): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_status", { spacePath, remoteCounts });
}

/** The sync result an unfinished Git operation would give, without syncing. */
export function getGitSyncPreflight(
  spacePath: string,
): Promise<SyncResultDto | null> {
  return invokeRuntime<SyncResultDto | null>("git_sync_preflight", {
    spacePath,
  });
}

export function fetchGitStatus(spacePath: string): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_fetch_status", { spacePath });
}

export function pushGit(spacePath: string): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_push", { spacePath });
}

export function syncGit(
  spacePath: string,
  background = false,
): Promise<SyncResultDto> {
  return invokeRuntime<SyncResultDto>("git_sync", { spacePath, background });
}

/**
 * An action that starts sync of the repository of `spacePath` in its rhythm
 * (Stage 11 1.E): a Space opened (also at start), the window got focus, or a
 * commit landed. With sync off, focus returns the counters its fetch read.
 */
export function triggerGitSync(input: {
  spacePath: string;
  trigger: "opened" | "focused" | "committed";
}): Promise<GitStatusDto | null> {
  return invokeRuntime<GitStatusDto | null>("git_sync_trigger", input);
}

/**
 * When the repository of `spacePath` last synced successfully on this
 * device, in milliseconds since the Unix epoch.
 */
export function getGitLastSynced(spacePath: string): Promise<number | null> {
  return invokeRuntime<number | null>("git_last_synced", { spacePath });
}

/** Publish the shown Spaces that still block the project, then sync it. */
export function publishGitSpaces(input: {
  projectPath: string;
  spaces: string[];
}): Promise<SpacesPublicationDto> {
  return invokeRuntime<SpacesPublicationDto>("git_publish_spaces", input);
}

export function saveGitHttpCredentials(input: {
  remoteUrl: string;
  username: string;
  password: string;
}): Promise<void> {
  return invokeRuntime<void>("git_save_http_credentials", input);
}

export function commitGitFile(input: {
  projectPath?: string | null;
  spacePath: string;
  filePath: string;
}): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_commit_file", {
    projectPath: input.projectPath ?? null,
    spacePath: input.spacePath,
    filePath: input.filePath,
  }).catch(rethrowGitSaveError);
}

export function commitGitAll(input: {
  projectPath?: string | null;
  spacePath: string;
}): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_commit_all", {
    projectPath: input.projectPath ?? null,
    spacePath: input.spacePath,
  }).catch(rethrowGitSaveError);
}

export function commitGitPaths(input: {
  projectPath?: string | null;
  spacePath: string;
  filePaths: string[];
}): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_commit_paths", {
    projectPath: input.projectPath ?? null,
    spacePath: input.spacePath,
    filePaths: input.filePaths,
  }).catch(rethrowGitSaveError);
}

export function continueGitResolve(input: {
  spacePath: string;
  paths: string[];
}): Promise<SyncResultDto> {
  return invokeRuntime<SyncResultDto>("git_resolve_continue", input);
}

/**
 * Merge the conflicted Svode service files of the merge in the repository by
 * the rule set (all, or the repository-relative `paths`), then continue the
 * merge.
 */
export function mergeGitServiceFiles(input: {
  spacePath: string;
  paths?: string[] | null;
}): Promise<SyncResultDto> {
  return invokeRuntime<SyncResultDto>("git_merge_service_files", {
    spacePath: input.spacePath,
    paths: input.paths ?? null,
  });
}

/** The unresolved paths under `spacePath`, relative to it, with their kinds. */
export function getGitConflictKinds(
  spacePath: string,
): Promise<GitPathConflictDto[]> {
  return invokeRuntime<GitPathConflictDto[]>("git_conflict_kinds", {
    spacePath,
  });
}

/**
 * The uncommitted groups of `paths` (relative to `spacePath`) with their
 * facts, as «Зафиксировать с агентом» hands them to an agent; nothing is
 * staged.
 */
export function getGitUncommittedGroups(input: {
  spacePath: string;
  paths: string[];
}): Promise<GitUncommittedGroupsDto> {
  return invokeRuntime<GitUncommittedGroupsDto>(
    "git_uncommitted_groups",
    input,
  );
}

/** The Git rules for agents, as the guide and the Svode skill state them. */
export function getGitAgentRules(): Promise<string> {
  return invokeRuntime<string>("git_agent_rules");
}

/** The conflicted file at `path` (relative to `spacePath`) with its places. */
export function getGitConflictFile(input: {
  spacePath: string;
  path: string;
}): Promise<GitConflictFileDto> {
  return invokeRuntime<GitConflictFileDto>("git_conflict_file", input);
}

/** Resolve a conflicted text file by the person's choice, then continue the merge. */
export function resolveGitConflictFile(input: {
  spacePath: string;
  path: string;
  resolution: GitFileResolutionDto;
}): Promise<SyncResultDto> {
  return invokeRuntime<SyncResultDto>("git_resolve_conflict_file", input);
}

/**
 * The conflicted Page at `path` (relative to `spacePath`) by its properties:
 * the frontmatter of its index stages merged key by key and the text below
 * them merged as text, or why it has no choice by properties.
 */
export function getPageMerge(input: {
  spacePath: string;
  path: string;
}): Promise<PageMergeDto> {
  return invokeRuntime<PageMergeDto>("git_page_merge", input);
}

/**
 * The conflicted Page at `path` composed from the `decisions` of its
 * disputed properties and the text `body` below them; nothing is written.
 */
export function composePageMerge(input: {
  spacePath: string;
  path: string;
  decisions: Record<string, PageMergeDecisionDto>;
  body: string;
}): Promise<PageMergeResultDto> {
  return invokeRuntime<PageMergeResultDto>("git_compose_page_merge", input);
}

/**
 * Size of the conflict markers Git writes for the Page at `path`: its
 * `conflict-marker-size` attribute, otherwise 7. Spawns Git, so call it only
 * for a body with a line starting with a run of `<` and a space.
 */
export function getGitConflictMarkerSize(input: {
  spacePath: string;
  path: string;
}): Promise<number> {
  return invokeRuntime<number>("git_conflict_marker_size", input);
}

/**
 * The base of each conflict block of the Page `content` the editor read at
 * `path` (relative to `spacePath`) with conflict markers of `markerSize`, in
 * the order of the blocks: `null` for a block without one, ambiguous blocks
 * included; `""` is an empty base.
 */
export function getPageConflictBases(input: {
  spacePath: string;
  path: string;
  content: string;
  markerSize: number;
}): Promise<(string | null)[]> {
  return invokeRuntime<(string | null)[]>("git_page_conflict_bases", input);
}

/** Abandon the merge a sync stopped in; returns the status after it. */
export function abortGitMerge(spacePath: string): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_merge_abort", { spacePath });
}

/**
 * Abort the stopped rebase, cherry-pick, revert or sequencer; returns the
 * status after it. `expectedHead` is the `head` of the sequence commits the
 * confirmation listed; the abort of a sequence without it, or after HEAD
 * changed, is refused with the cause `state_changed`.
 */
export function abortGitOperation(
  spacePath: string,
  expectedHead: string | null,
): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_operation_abort", {
    spacePath,
    expectedHead,
  });
}

export function publishGit(spacePath: string): Promise<GitStatusDto> {
  return invokeRuntime<GitStatusDto>("git_publish", { spacePath });
}

export function getGitUserPolicy(input: {
  spacePath: string;
  projectPath?: string | null;
}): Promise<GitUserPolicyDto> {
  return invokeRuntime<GitUserPolicyDto>("git_get_user_policy", {
    spacePath: input.spacePath,
    projectPath: input.projectPath ?? null,
  });
}

export function setGitUserPolicy(input: {
  spacePath: string;
  projectPath?: string | null;
  policy: GitUserPolicyDto;
}): Promise<void> {
  return invokeRuntime<void>("git_set_user_policy", {
    spacePath: input.spacePath,
    projectPath: input.projectPath ?? null,
    policy: input.policy,
  });
}

export function getGitRemote(spacePath: string): Promise<string | null> {
  return invokeRuntime<string | null>("git_get_remote", { spacePath });
}

export function setGitRemote(
  input: SetGitRemoteInputDto,
): Promise<GitSetRemoteResultDto> {
  return invokeRuntime<GitSetRemoteResultDto>("git_set_remote", input);
}

export function getSpaceGitType(
  input: GetSpaceGitTypeInputDto,
): Promise<SpaceGitTypeDto> {
  return invokeRuntime<SpaceGitTypeDto>("get_space_git_type", input);
}

export function getGitSubmoduleUrl(
  input: GetGitSubmoduleUrlInputDto,
): Promise<string | null> {
  return invokeRuntime<string | null>("git_get_submodule_url", input);
}

export function listenGitCommitted(
  spacePath: string,
  handler: (event: { payload: GitCommittedEventDto }) => void,
): Promise<() => void> {
  return listenSpaceWatchSignal((signal) => {
    if (
      signal.name === "git:committed" &&
      signal.payload.spacePath === spacePath
    )
      handler({ payload: signal.payload });
  }, spacePath);
}

type GitTransferFrame =
  | { type: "snapshot"; position: number; items: GitTransferEventDto[] }
  | { type: "update"; position: number; update: GitTransferEventDto };

/** Follow foreground and background transfers of all repositories in the project. */
export async function listenGitTransfer(
  projectPath: string,
  handler: (event: GitTransferEventDto) => void,
): Promise<() => void> {
  const connectionId = await runtimeSignalConnection();
  let active = true;
  let position = -1;
  const subscriptionId = await openRuntimeStream<number, GitTransferFrame>(
    "subscribe_git_transfer",
    { projectPath },
    (frame) => {
      if (!active || frame.position <= position) return;
      position = frame.position;
      if (frame.type === "snapshot") {
        for (const item of frame.items) handler(item);
      } else {
        handler(frame.update);
      }
    },
    connectionId,
  );
  return () => {
    if (!active) return;
    active = false;
    void invokeRuntime(
      "unsubscribe_git_transfer",
      { subscriptionId, projectPath },
      connectionId,
    ).catch((error: unknown) =>
      console.warn("Failed to release Git transfer subscription:", error),
    );
  };
}

export function getUnpushedCommits(
  spacePath: string,
): Promise<UnpushedCommitDto[]> {
  return invokeRuntime<UnpushedCommitDto[]>("git_unpushed_commits", {
    spacePath,
  });
}

export function getGitPublicationStatus(spacePath: string) {
  return invokeRuntime<PublicationStatusDto | null>("git_publication_status", {
    spacePath,
  });
}

export function retryGitParent(input: {
  spacePath: string;
  expectedHead: string;
  expectedParent: string;
  expectedTarget: string;
}) {
  return invokeRuntime<PublicationStatusDto>("git_retry_parent", input);
}

function listenGitProjectSignal(
  projectPath: string,
  handler: (signal: ProjectGitSignal) => void,
) {
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      switch (signal.name) {
        case "git:publication":
        case "git:auto-version":
        case "git:sync-state":
          if (signal.payload.projectPath === projectPath) handler(signal);
      }
    },
  );
}

export function listenGitPublication(
  projectPath: string,
  handler: (event: PublicationStatusDto & { spacePath: string }) => void,
) {
  return listenGitProjectSignal(projectPath, (signal) => {
    if (signal.name === "git:publication") handler(signal.payload);
  });
}

/**
 * The result of automatic content versions of a repository (Stage 11 1.E):
 * the refused commit as the error of a save, or `null` when versions land
 * again.
 */
export function listenGitAutoVersion(
  projectPath: string,
  handler: (event: { repository: string; error: unknown }) => void,
) {
  return listenGitProjectSignal(projectPath, (signal) => {
    if (signal.name === "git:auto-version") handler(signal.payload);
  });
}

/** Close open content groups: the one the user left, or all of the Spaces. */
export function closeGitVersionGroups(input: {
  spacePaths: string[];
  left?: string | null;
}): Promise<void> {
  return invokeRuntime<void>("git_close_version_groups", {
    spacePaths: input.spacePaths,
    left: input.left ?? null,
  });
}

export function listenGitSyncState(
  projectPath: string,
  handler: (event: {
    repository: string;
    active: boolean;
    /** No person started the operation: it shows no progress. */
    background?: boolean;
    report: SyncResultDto | null;
    error: unknown;
    /** When the repository synced, for a finished successful sync. */
    syncedAt?: number | null;
  }) => void,
) {
  return listenGitProjectSignal(projectPath, (signal) => {
    if (signal.name === "git:sync-state") handler(signal.payload);
  });
}
