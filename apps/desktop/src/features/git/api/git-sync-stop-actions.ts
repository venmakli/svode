import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";
import { coalesceByKey } from "@/shared/lib/coalesce-by-key";
import {
  abortGitMerge,
  abortGitOperation,
  getGitSyncPreflight,
} from "@/platform/git/git-api";
import {
  syncMergedFromResult,
  syncStopFromResult,
  syncStopIsBackgroundPreflight,
  useGitStore,
  type GitStatus,
  type GitSyncStop,
  type SyncResult,
} from "../model";
import { toGitStatus, toSyncResult } from "./git-mappers";
import { refreshGitRemoteStatus, refreshGitStatus } from "./git-status-actions";

/**
 * Keep the repository's sync stop, the service files it names as merged,
 * the items it renumbered and the LFS content it left to send in step with
 * what a sync reported. A refused automatic commit is not a sync state: it
 * lasts until the next automatic version.
 */
export function recordSyncStop(path: string, result: SyncResult) {
  const git = useGitStore.getState();
  const stop = syncStopFromResult(result);
  if (stop !== undefined) git.setSyncStop(path, stop);
  const merged = syncMergedFromResult(result);
  if (merged !== undefined) git.setSyncMerged(path, merged);
  if (result.type === "Success") git.setSyncUnsent(path, result.unsent ?? null);
}

/**
 * Keep the publication stop in step with a failed sync: the guard's refusal
 * sets it, any other failure ends it and leaves other stops as they are.
 */
export function recordPublicationStop(path: string, stop: GitSyncStop | null) {
  if (stop || currentStop(path)?.kind === "publication")
    useGitStore.getState().setSyncStop(path, stop);
}

/**
 * Read the unfinished Git operation of the repository without syncing. A
 * publication stop and the stops of a background preflight are not states
 * of the repository: they last until the next sync; a commit stop lasts
 * until the next automatic version. One read per path at a time; the calls
 * during it share one read after it.
 */
export const refreshGitSyncStop = coalesceByKey(readGitSyncStop);

async function readGitSyncStop(path: string): Promise<void> {
  const before = currentStop(path);
  const dto = await getGitSyncPreflight(path);
  if (before !== currentStop(path)) return;
  const preflight = dto
    ? (syncStopFromResult(toSyncResult(dto)) ?? null)
    : null;
  useGitStore
    .getState()
    .setSyncStop(
      path,
      preflight ??
        (before &&
        (before.kind === "publication" || syncStopIsBackgroundPreflight(before))
          ? before
          : null),
    );
}

function currentStop(path: string): GitSyncStop | undefined {
  const git = useGitStore.getState();
  return git.syncStop[git.statuses[path]?.repository ?? path];
}

/**
 * Cancel the sync stopped by a merge conflict: the repository returns to its
 * state before the merge, and the incoming changes show as incoming again.
 */
export async function abortGitSyncMerge(path: string): Promise<void> {
  const sameChannel = useGitStore.getState().captureStatus(path);
  try {
    applyAborted(path, toGitStatus(await abortGitMerge(path)), sameChannel());
  } catch (error) {
    if (error instanceof RuntimeOutcomeUnknownError)
      await Promise.allSettled([
        sameChannel() && refreshGitStatus(path),
        refreshGitSyncStop(path),
      ]);
    throw error;
  }
  if (sameChannel()) await refreshGitRemoteStatus(path).catch(() => {});
}

/**
 * Abort the rebase, cherry-pick, revert or sequencer that stops sync: the
 * branch and the files return to the state before it. `expectedHead` is the
 * HEAD of the sequence commits the stop listed.
 */
export async function abortGitOperationStop(
  path: string,
  expectedHead: string | null,
): Promise<void> {
  const sameChannel = useGitStore.getState().captureStatus(path);
  try {
    applyAborted(
      path,
      toGitStatus(await abortGitOperation(path, expectedHead)),
      sameChannel(),
    );
  } catch (error) {
    if (error instanceof RuntimeOutcomeUnknownError)
      await Promise.allSettled([
        sameChannel() && refreshGitStatus(path),
        refreshGitSyncStop(path),
      ]);
    throw error;
  }
  if (sameChannel()) await refreshGitRemoteStatus(path).catch(() => {});
}

function applyAborted(path: string, status: GitStatus, sameChannel: boolean) {
  if (!sameChannel) return;
  const git = useGitStore.getState();
  git.applyStatus(path, status);
  git.setSyncStop(path, null);
}
