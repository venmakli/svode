import {
  recordSavedPublication,
  recordSyncPublication,
  refreshGitPublication,
} from "./git-publication-actions";
import { gitBranchErrorMessage } from "./git-branch-error";
import {
  gitSyncErrorMessage,
  toGitPublicationBlock,
  toGitPublicationStop,
} from "./git-sync-error";
import { isGitStatusConfirmed, useGitStore } from "../model";
import {
  commitGitAll,
  commitGitFile,
  commitGitPaths,
  continueGitResolve as continuePlatformGitResolve,
  mergeGitServiceFiles as mergePlatformGitServiceFiles,
  syncGit,
  triggerGitSync,
  getGitStatus as getPlatformGitStatus,
} from "@/platform/git/git-api";
import {
  dirtyPathsForGitSaveScope,
  normalizeGitStatusPath,
  type GitSaveScope,
  type GitStatus,
  type GitSyncOutcome,
} from "../model";
import { toGitStatus, toSyncResult } from "./git-mappers";
import {
  recordPublicationStop,
  recordSyncStop,
  refreshGitSyncStop,
} from "./git-sync-stop-actions";
import { refreshGitRemoteStatus, refreshGitStatus } from "./git-status-actions";
import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listSpaces } from "@/platform/space/space-api";
import * as m from "@/paraglide/messages.js";

export interface GitCommitResult {
  status: GitStatus;
  committedPaths: string[];
}

function retainBranchError(error: unknown, spacePath: string) {
  const message = gitBranchErrorMessage(error);
  if (message) useGitStore.getState().setBranchError(spacePath, message);
}

export interface GitAutoSyncOptions {
  onSyncOutcome?: (outcome: GitSyncOutcome) => void;
}

/**
 * Run pull+push for the space and return a typed outcome to callers.
 * Updates per-space syncing/error state in the git store; only an explicit
 * sync shows that it runs (Stage 11 1.E).
 */
export async function syncSpace(
  spacePath: string,
  background = false,
): Promise<GitSyncOutcome> {
  return runSync(spacePath, () => syncGit(spacePath, background), !background);
}

export async function runSync(
  spacePath: string,
  execute: () => ReturnType<typeof syncGit>,
  indicate = true,
): Promise<GitSyncOutcome> {
  const git = useGitStore.getState();
  const request = git.beginSync(spacePath, indicate);
  const sameChannel = git.captureStatus(spacePath);
  try {
    const dto = await execute();
    const result = toSyncResult(dto);
    if (!request.current() || !sameChannel()) return result;
    if (dto.type === "success" && dto.remoteStatus) {
      git.applyRemoteStatus(spacePath, toGitStatus(dto.remoteStatus));
    }
    recordSyncPublication(spacePath, result);
    recordSyncStop(spacePath, result);
    switch (result.type) {
      case "Success":
        if (dto.type === "success" && !dto.remoteStatus) {
          void refreshGitRemoteStatus(spacePath).catch(() => {});
          await refreshGitStatus(spacePath).catch(() => {});
        }
        return result;
      case "NoRemote":
        // Silent — no remote configured is a normal state.
        return result;
      case "Conflict":
      case "UnmergedFiles":
        await refreshGitStatus(spacePath);
        return result;
      case "OperationInProgress":
      case "IncomingConflict":
      case "ExplicitSyncRequired":
      case "Unresolved":
        // Nothing changed in the repository; the stop or finding says why.
        return result;
      case "IntegrationAfterTurn":
        // Fetched only: the counters show the incoming changes.
        void refreshGitRemoteStatus(spacePath).catch(() => {});
        return result;
      case "Resolved":
        await refreshGitStatus(spacePath);
        return result;
      case "AuthRequired":
        git.setSyncError(spacePath, "auth");
        return result;
    }
  } catch (err) {
    if (err instanceof RuntimeOutcomeUnknownError) {
      await reconcileUnknownGitOutcome(spacePath, sameChannel);
      if (request.current() && sameChannel())
        git.setSyncError(spacePath, err.message);
      return { type: "Unknown", message: err.message };
    }
    console.error("git_sync failed:", err);
    const branchMessage = gitBranchErrorMessage(err);
    const message = gitSyncErrorMessage(err);
    const block = toGitPublicationBlock(err) ?? undefined;
    const stop = toGitPublicationStop(err) ?? undefined;
    const failed = { type: "Failed" as const, message, block, stop };
    if (!request.current() || !sameChannel()) return failed;
    if (branchMessage) git.setBranchError(spacePath, branchMessage);
    git.setPublicationBlock(spacePath, block ?? null);
    recordPublicationStop(spacePath, stop ?? null);
    git.setSyncError(
      spacePath,
      branchMessage || block || stop ? null : message,
    );
    return failed;
  } finally {
    request.finish();
  }
}

/** A lost reply is not proof of failure. Read host evidence only; never
 * repeat sync, push, resolution or an accepted commit implicitly. */
export async function reconcileUnknownGitOutcome(
  path: string,
  sameChannel = useGitStore.getState().captureStatus(path),
) {
  await Promise.allSettled([
    sameChannel() && refreshGitStatus(path),
    refreshGitSyncStop(path),
    refreshGitPublication(path),
    sameChannel() &&
      getPlatformGitStatus(path, true).then((dto) => {
        if (sameChannel())
          useGitStore.getState().applyRemoteStatus(path, toGitStatus(dto));
      }),
  ]);
}

/**
 * Stage one file, commit, then auto-sync if enabled.
 * Triggered by ⌘S after the editor wrote the file to disk.
 * When projectPath is provided, the backend routes the commit
 * to the correct repo based on the space's git type.
 */
export async function commitFileAndMaybeSync(
  spacePath: string,
  filePath: string,
  projectPath?: string,
): Promise<GitCommitResult | null> {
  const sameChannel = useGitStore.getState().captureStatus(spacePath);
  let result: GitCommitResult;
  try {
    const saved = await commitGitFile({
      projectPath,
      spacePath,
      filePath,
    });
    recordSavedPublication(spacePath, saved);
    const status = toGitStatus(saved);
    if (sameChannel()) useGitStore.getState().applyStatus(spacePath, status);
    result = {
      status,
      committedPaths: status.files.some((file) => file.path === filePath)
        ? []
        : [filePath],
    };
  } catch (err) {
    console.error("git_commit_file failed:", err);
    retainBranchError(err, spacePath);
    if (err instanceof RuntimeOutcomeUnknownError)
      await reconcileUnknownGitOutcome(spacePath, sameChannel);
    else if (sameChannel()) await refreshGitStatus(spacePath);
    throw err;
  }
  useGitStore.getState().setBranchError(spacePath, null);
  publishAfterCommit(spacePath);
  return result;
}

/**
 * Stage all changes, commit, then auto-sync if enabled.
 * Triggered by ⌘⇧S or by the space "Commit all" menu item.
 * When projectPath is provided, the backend routes the commit
 * to the correct repo based on the space's git type.
 */
export async function commitAllSpace(
  spacePath: string,
  projectPath?: string,
): Promise<GitCommitResult | null> {
  const sameChannel = useGitStore.getState().captureStatus(spacePath);
  const previousDirtyPaths =
    useGitStore
      .getState()
      .statuses[spacePath]?.files.map((file) => file.path) ?? [];
  let result: GitCommitResult;
  try {
    const saved = await commitGitAll({
      projectPath,
      spacePath,
    });
    recordSavedPublication(spacePath, saved);
    const status = toGitStatus(saved);
    if (sameChannel()) useGitStore.getState().applyStatus(spacePath, status);
    const stillDirty = new Set(
      status.files.map((file) => normalizeGitStatusPath(file.path)),
    );
    result = {
      status,
      committedPaths: previousDirtyPaths.filter(
        (path) => !stillDirty.has(path),
      ),
    };
  } catch (err) {
    console.error("git_commit_all failed:", err);
    retainBranchError(err, spacePath);
    if (err instanceof RuntimeOutcomeUnknownError)
      await reconcileUnknownGitOutcome(spacePath, sameChannel);
    else if (sameChannel()) await refreshGitStatus(spacePath);
    throw err;
  }
  useGitStore.getState().setBranchError(spacePath, null);
  publishAfterCommit(spacePath);
  return result;
}

export async function commitPathsAndMaybeSync(
  spacePath: string,
  filePaths: string[],
  projectPath?: string,
): Promise<GitCommitResult | null> {
  const targetPaths = uniqueGitStatusPaths(filePaths);
  if (targetPaths.length === 0) return null;

  const targets = new Set(targetPaths);
  const sameChannel = useGitStore.getState().captureStatus(spacePath);
  const previousDirtyPaths =
    useGitStore
      .getState()
      .statuses[spacePath]?.files.map((file) => file.path)
      .filter((path) => targets.has(normalizeGitStatusPath(path))) ?? [];
  let result: GitCommitResult;
  try {
    const saved = await commitGitPaths({
      projectPath,
      spacePath,
      filePaths: targetPaths,
    });
    recordSavedPublication(spacePath, saved);
    const status = toGitStatus(saved);
    if (sameChannel()) useGitStore.getState().applyStatus(spacePath, status);
    const stillDirty = new Set(status.files.map((file) => file.path));
    result = {
      status,
      committedPaths: uniqueGitStatusPaths([
        ...previousDirtyPaths,
        ...targetPaths,
      ]).filter((path) => !stillDirty.has(path)),
    };
  } catch (err) {
    console.error("git_commit_paths failed:", err);
    retainBranchError(err, spacePath);
    if (err instanceof RuntimeOutcomeUnknownError)
      await reconcileUnknownGitOutcome(spacePath, sameChannel);
    else if (sameChannel()) await refreshGitStatus(spacePath);
    throw err;
  }
  useGitStore.getState().setBranchError(spacePath, null);
  publishAfterCommit(spacePath);
  return result;
}

export async function commitSaveScopeAndMaybeSync(
  spacePath: string,
  scope: GitSaveScope,
  extraPaths: string[],
  projectPath?: string,
): Promise<GitCommitResult | null> {
  const previous = useGitStore.getState().statuses[spacePath];
  const refresh = refreshGitStatus(spacePath);
  const current = useGitStore.getState().captureStatus(spacePath);
  await refresh;
  if (!current()) return null;
  const state = useGitStore.getState();
  // A file event can supersede this read while its replacement is still
  // queued. Every applied snapshot is a new object; never reuse the old one.
  // Explicit paths just written by the editor are independent of this list.
  const status =
    state.statuses[spacePath] !== previous &&
    isGitStatusConfirmed(state, spacePath)
      ? state.statuses[spacePath]
      : undefined;
  const filePaths = dirtyPathsForGitSaveScope(status, scope, extraPaths);
  return commitPathsAndMaybeSync(spacePath, filePaths, projectPath);
}

/**
 * Mark the resolved paths and finish the merge once no conflict remains.
 */
export async function continueGitResolve(
  spacePath: string,
  paths: string[],
  options?: GitAutoSyncOptions,
): Promise<void> {
  const outcome = await runSync(spacePath, () =>
    continuePlatformGitResolve({ spacePath, paths }),
  );
  options?.onSyncOutcome?.(outcome);
}

/**
 * «Слить служебные файлы Svode»: merge the conflicted Svode service files of
 * the merge in the repository by the rule set (all, or the
 * repository-relative `paths`), then continue the merge.
 */
export function mergeGitServiceFiles(
  repositoryPath: string,
  paths?: string[],
): Promise<GitSyncOutcome> {
  return runSync(repositoryPath, () =>
    mergePlatformGitServiceFiles({ spacePath: repositoryPath, paths }),
  );
}

/**
 * «Синхронизировать пространство» for a Space pointer the project merge left
 * in conflict: sync the Space at `pointerPath`, whose new revision then
 * contains both sides, and let the merge take it. The Space outcome comes
 * back when its own sync did not finish.
 */
export async function syncGitPointerSpace(
  repositoryPath: string,
  pointerPath: string,
): Promise<{ space: GitSyncOutcome; project?: GitSyncOutcome }> {
  const relative = normalizeGitStatusPath(pointerPath);
  const target = isRemoteCopyKey(repositoryPath)
    ? (await listSpaces(repositoryPath)).find(
        (item) => normalizeGitStatusPath(item.relativePath ?? "") === relative,
      )?.path
    : `${repositoryPath.replace(/[/\\]+$/, "")}/${relative}`;
  if (!target)
    return {
      space: { type: "Failed", message: m.git_sync_service_space_not_synced() },
    };
  const space = await syncSpace(target);
  if (space.type !== "Success") return { space };
  return {
    space,
    project: await mergeGitServiceFiles(repositoryPath, [pointerPath]),
  };
}

/**
 * A commit landed: with sync on, its publication joins the rhythm of the
 * repository, whichever commit toggles are on (Stage 11 1.E).
 */
function publishAfterCommit(spacePath: string) {
  void triggerGitSync({ spacePath, trigger: "committed" }).catch((err) =>
    console.debug("sync after commit not planned:", err),
  );
}

function uniqueGitStatusPaths(paths: readonly string[]): string[] {
  const seen = new Set<string>();
  const unique: string[] = [];
  for (const path of paths) {
    const normalized = normalizeGitStatusPath(path);
    if (!normalized || seen.has(normalized)) continue;
    seen.add(normalized);
    unique.push(normalized);
  }
  return unique;
}
