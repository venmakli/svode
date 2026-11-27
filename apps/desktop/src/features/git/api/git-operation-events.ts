import { listenGitSyncState } from "@/platform/git/git-api";
import type { SyncResultDto } from "@/platform/git/git-types";
import { useGitStore } from "../model";
import { gitBranchErrorMessage } from "./git-branch-error";
import {
  gitSyncErrorMessage,
  toGitPublicationBlock,
  toGitPublicationStop,
} from "./git-sync-error";
import { toGitStatus, toSyncResult } from "./git-mappers";
import { recordSyncPublication } from "./git-publication-actions";
import { recordPublicationStop, recordSyncStop } from "./git-sync-stop-actions";

type GitOperationEvent = Parameters<
  Parameters<typeof listenGitSyncState>[1]
>[0];

export function listenGitOperationOutcomes(
  projectPath: string,
  onStop: () => void,
) {
  const foreground = new Map<string, number>();
  const background = new Map<string, number>();
  let retained = true;
  let unlisten: (() => void) | undefined;
  const stopIfIdle = () => {
    if (retained || !unlisten || foreground.size || background.size) return;
    unlisten();
    unlisten = undefined;
    onStop();
  };
  const ready = listenGitSyncState(projectPath, (event) => {
    const pending = event.background ? background : foreground;
    const count = pending.get(event.repository) ?? 0;
    if (!retained && (event.active || count === 0)) return;

    if (event.active) pending.set(event.repository, count + 1);
    else if (count > 1) pending.set(event.repository, count - 1);
    else pending.delete(event.repository);

    // Outcomes that started before this subscription can still refresh the
    // view. Only balance activity that this subscription observed.
    recordGitOperationOutcome(event, event.active || count > 0);
    stopIfIdle();
  }).then(
    (stop) => {
      unlisten = stop;
      stopIfIdle();
    },
    (error: unknown) => {
      onStop();
      throw error;
    },
  );
  return {
    ready,
    retain() {
      retained = true;
    },
    release() {
      // Hold the old scope until its observed operations settle.
      retained = false;
      stopIfIdle();
    },
  };
}

export function recordGitOperationOutcome(
  event: GitOperationEvent,
  trackActivity = true,
) {
  const git = useGitStore.getState();
  const path = event.repository;
  // Only an explicit sync shows that it runs (Stage 11 1.E); a background
  // one shows its result.
  if (!event.background && trackActivity)
    git.updateBackendSyncing(path, event.active);
  if (event.syncedAt != null) git.setLastSynced(path, event.syncedAt);
  if (event.active) {
    git.setSyncError(path, null);
    git.setPublicationBlock(path, null);
    git.setBranchError(path, null);
    return;
  }
  recordGitSyncResult(path, event.report, event.error);
}

/** Record a finished sync of `path` from its report or error. */
export function recordGitSyncResult(
  path: string,
  report: SyncResultDto | null | undefined,
  error: unknown,
) {
  const git = useGitStore.getState();
  if (error) {
    const branch = gitBranchErrorMessage(error);
    const block = toGitPublicationBlock(error);
    const stop = toGitPublicationStop(error);
    git.setBranchError(path, branch);
    git.setPublicationBlock(path, block);
    recordPublicationStop(path, stop);
    git.setSyncError(
      path,
      branch || block || stop ? null : gitSyncErrorMessage(error),
    );
    return;
  }
  if (!report) return;
  const outcome = toSyncResult(report);
  recordSyncPublication(path, outcome);
  recordSyncStop(path, outcome);
  if (report.type === "success" && report.remoteStatus) {
    git.applyRemoteStatus(path, toGitStatus(report.remoteStatus));
  }
  if (outcome.type === "AuthRequired") git.setSyncError(path, "auth");
}
