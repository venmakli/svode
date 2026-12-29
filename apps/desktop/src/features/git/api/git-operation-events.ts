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
type StatusDelivery = "all" | "counters" | "ignore";

export function listenGitOperationOutcomes(
  projectPath: string,
  onStop: () => void,
) {
  type Activity = { count: number; sameChannel: () => boolean };
  const foreground = new Map<string, Activity>();
  const background = new Map<string, Activity>();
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
    const activity = pending.get(event.repository);
    if (!retained && (event.active || !activity)) return;

    // Keep one busy indication for overlapping operations. After a gap,
    // the previous completion may never arrive: the next start owns it.
    if (event.active) {
      if (activity?.sameChannel()) activity.count++;
      else
        pending.set(event.repository, {
          count: 1,
          sameChannel: useGitStore.getState().captureStatus(event.repository),
        });
    } else if (activity && --activity.count === 0)
      pending.delete(event.repository);

    // An outcome without its start may update the counters. Its file list
    // cannot be attributed to the current subscription.
    recordGitOperationOutcome(
      event,
      event.active ? !activity : activity?.count === 0,
      !retained || (!event.active && activity && !activity.sameChannel())
        ? "ignore"
        : activity
          ? "all"
          : "counters",
    );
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
  delivery: StatusDelivery = "all",
) {
  const git = useGitStore.getState();
  const path = event.repository;
  // Only an explicit sync shows that it runs (Stage 11 1.E); a background
  // one shows its result.
  if (!event.background && trackActivity)
    git.updateBackendSyncing(path, event.active);
  if (event.syncedAt != null) git.setLastSynced(path, event.syncedAt);
  if (delivery === "ignore") return;
  if (event.active) {
    git.setSyncError(path, null);
    git.setPublicationBlock(path, null);
    git.setBranchError(path, null);
    return;
  }
  recordGitSyncResult(path, event.report, event.error, delivery);
}

/** Record a finished sync of `path` from its report or error. */
export function recordGitSyncResult(
  path: string,
  report: SyncResultDto | null | undefined,
  error: unknown,
  delivery: "all" | "counters" = "all",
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
    git.applyRemoteStatus(
      path,
      toGitStatus(report.remoteStatus),
      delivery === "all",
    );
  }
  if (outcome.type === "AuthRequired") git.setSyncError(path, "auth");
}
