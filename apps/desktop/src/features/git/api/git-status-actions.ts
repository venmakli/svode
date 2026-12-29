import { coalesceByKey } from "@/shared/lib/coalesce-by-key";
import {
  fetchGitStatus as fetchPlatformGitStatus,
  getGitStatus as getPlatformGitStatus,
} from "@/platform/git/git-api";
import { useGitStore, type GitStatus } from "../model";
import { toGitStatus } from "./git-mappers";
import { gitStatusFailureFromError } from "./git-status-error";
import { gitSyncErrorMessage } from "./git-sync-error";
import { watchGitStatus } from "./git-watch-actions";

export async function getGitStatusSnapshot(
  spacePath: string,
): Promise<GitStatus> {
  return toGitStatus(await getPlatformGitStatus(spacePath));
}

// A queued read belongs to the most recent request, even if a different
// subscription is still finishing the previous read of this path.
const queued = new Map<string, () => boolean>();
const readStatus = coalesceByKey(async (spacePath: string) => {
  const current = queued.get(spacePath);
  queued.delete(spacePath);
  if (!current?.()) return;
  await useGitStore
    .getState()
    .refreshStatus(
      spacePath,
      () => getGitStatusSnapshot(spacePath),
      gitStatusFailureFromError,
    );
});

function requestStatus(path: string) {
  queued.set(path, useGitStore.getState().captureStatus(path));
  return readStatus(path);
}

const watches = new Map<
  string,
  {
    owner: string;
    consumers: number;
    watch: ReturnType<typeof watchGitStatus>;
  }
>();

export function retainGitStatus(project: string, path: string, owner: string) {
  let entry = watches.get(path);
  if (!entry || entry.owner !== owner || !entry.watch.current()) {
    entry?.watch.dispose();
    entry = {
      owner,
      consumers: 0,
      watch: watchGitStatus(project, path, owner, () => requestStatus(path)),
    };
    watches.set(path, entry);
  }
  const retained = entry;
  retained.consumers++;
  return () => {
    if (--retained.consumers || watches.get(path) !== retained) return;
    watches.delete(path);
    retained.watch.dispose();
  };
}

export function refreshGitStatus(path: string) {
  return watches.get(path)?.watch.refresh() ?? requestStatus(path);
}

export async function fetchGitStatusSnapshot(
  spacePath: string,
): Promise<GitStatus> {
  return toGitStatus(await fetchPlatformGitStatus(spacePath));
}

/**
 * Read the remote counters of the Space into the store: one read per Space
 * at a time, and the calls during it share one read after it.
 */
export const refreshGitRemoteStatus = coalesceByKey(
  (spacePath: string): Promise<GitStatus> =>
    useGitStore.getState().refreshRemoteStatus(
      spacePath,
      () => fetchGitStatusSnapshot(spacePath),
      gitSyncErrorMessage,
      async () => toGitStatus(await getPlatformGitStatus(spacePath, true)),
    ),
);
