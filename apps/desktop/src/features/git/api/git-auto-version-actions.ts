import {
  closeGitVersionGroups,
  getGitAutoVersion,
  listenGitAutoVersion,
} from "@/platform/git/git-api";
import { toGitSaveFailureDto } from "@/platform/git/save-errors";
import { RuntimeCopySupersededError } from "@/platform/runtime/client";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import {
  listenProjectConnection,
  listenRuntimeRefresh,
} from "@/platform/runtime/signals";
import { useGitStore } from "../model";
import { gitBranchErrorMessage } from "./git-branch-error";

type Event = { repository: string; error: unknown };

export function recordAutoVersionOutcome(project: string, event: Event) {
  const git = useGitStore.getState();
  if (event.error !== null) {
    git.setAutoVersion(event.repository, {
      project,
      kind: "commit",
      cause: toGitSaveFailureDto(event.error),
      branchMessage: gitBranchErrorMessage(event.error),
    });
  } else if (git.autoVersion[event.repository]?.project === project) {
    git.setAutoVersion(event.repository, null);
  }
}

function markUnknown(project: string, repository: string) {
  const git = useGitStore.getState();
  const stop = git.autoVersion[repository];
  if (stop?.project !== project || stop.unknown) return;
  git.setAutoVersion(repository, {
    project,
    kind: "commit",
    unknown: true,
    cause: null,
    branchMessage: null,
  });
}

/** One confirmed project subscription. The widget can select a session's
 * repository instead of the active Space, including one without a remote. */
export function observeAutoVersions(projectPath: string, project: string) {
  const session = getActiveCopySession();
  let disposed = false;
  let subscribing = false;
  let refreshedDuringSubscribe = false;
  let offline = false;
  let release: (() => void) | undefined;
  let recovery: (() => void)[] | undefined;
  let selected = "";
  let revision = 0;
  const latest = new Map<string, number>();
  const failed = new Set<string>();
  const liveLegacy = new Set<string>();
  const pending = new Map<string, { event?: Event; version: number }>();
  const current = () => !disposed && session === getActiveCopySession();
  const repositoryOf = (path: string) =>
    useGitStore.getState().statuses[path]?.repository ?? path;

  function invalidate(path: string, event?: Event) {
    if (!current() || !path || offline) return;
    const repository = repositoryOf(path);
    const version = ++revision;
    latest.set(repository, version);
    const request = pending.get(repository);
    if (request) {
      if (event) request.event = event;
      request.version = version;
      return;
    }
    const next = { event, version };
    pending.set(repository, next);
    if (release) void read(repository, next);
  }

  async function read(
    repository: string,
    request: { event?: Event; version: number },
  ) {
    const { version, event } = request;
    const live = () => current() && pending.get(repository) === request;
    try {
      const result = await getGitAutoVersion(repository);
      if (!live() || request.version !== version) return;
      // The first read of an inline Space can discover its physical root.
      // A newer read or signal for that root always wins.
      const resolved = result?.repository ?? repository;
      if (
        repositoryOf(resolved) !== resolved ||
        (latest.get(resolved) ?? 0) > version
      )
        return;
      latest.set(resolved, version);
      failed.delete(repository);
      if (result === null) {
        // An older owner can still confirm an outcome on this subscription.
        // Selecting another Space and returning is not a missed event.
        if (event && event.repository === repository) {
          liveLegacy.add(repository);
          recordAutoVersionOutcome(project, event);
        } else if (!liveLegacy.has(repository)) markUnknown(project, resolved);
      } else if (result.state === "unknown") {
        markUnknown(project, resolved);
      } else {
        recordAutoVersionOutcome(project, {
          repository: resolved,
          error: result.state === "stopped" ? result.error : null,
        });
      }
    } catch (error) {
      if (
        !live() ||
        request.version !== version ||
        error instanceof RuntimeCopySupersededError
      )
        return;
      failed.add(repository);
      markUnknown(project, repository);
    } finally {
      if (live()) {
        if (request.version !== version) void read(repository, request);
        else pending.delete(repository);
      }
    }
  }

  function warnings() {
    const stops = useGitStore.getState().autoVersion;
    return Object.keys(stops).filter((path) => stops[path].project === project);
  }

  function unavailable() {
    if (!current()) return;
    pending.clear();
    liveLegacy.clear();
    for (const path of warnings()) markUnknown(project, path);
  }

  function refresh() {
    if (!current()) return;
    offline = false;
    if (subscribing) refreshedDuringSubscribe = true;
    liveLegacy.clear();
    const paths = new Set([
      repositoryOf(selected),
      ...warnings(),
      ...pending.keys(),
      ...failed,
    ]);
    pending.clear();
    for (const path of paths) invalidate(path);
    void subscribe();
  }

  async function subscribe() {
    if (!current() || subscribing || release || offline) return;
    subscribing = true;
    refreshedDuringSubscribe = false;
    try {
      // Keep listening for recovery even if declaring the project interest
      // fails. Only a refresh or an explicit dialog retry repeats that call.
      if (!recovery) {
        const listeners = await Promise.allSettled([
          listenRuntimeRefresh((notice) => {
            if (notice.projectPath === projectPath) refresh();
          }),
          listenProjectConnection(({ projectPath: path, status }) => {
            if (path !== projectPath || !current()) return;
            if (status.phase === "connected" || status.phase === "restarted") {
              // Previously confirmed interests wait for hydration's refresh.
              if (!release && offline) refresh();
            } else {
              offline = true;
              unavailable();
            }
          }),
        ]);
        const stops = listeners.flatMap((listener) =>
          listener.status === "fulfilled" ? [listener.value] : [],
        );
        if (!current() || stops.length !== listeners.length) {
          for (const stop of stops) stop();
          unavailable();
          return;
        }
        recovery = stops;
      }
      if (offline) return;
      const stop = await listenGitAutoVersion(projectPath, (event) =>
        invalidate(event.repository, event),
      );
      if (!current()) return stop();
      if (!pending.has(repositoryOf(selected))) invalidate(selected);
      for (const path of warnings()) {
        if (!pending.has(path)) invalidate(path);
      }
      release = stop;
      for (const [path, request] of pending) void read(path, request);
    } catch {
      // Hydration may have beaten a rejection from the previous channel.
      // Preserve its queued reads and retry once for that refresh.
      if (!refreshedDuringSubscribe) unavailable();
    } finally {
      subscribing = false;
      if (refreshedDuringSubscribe && !release) void subscribe();
    }
  }

  void subscribe();
  return {
    select(path: string) {
      selected = path;
      invalidate(path);
    },
    retry() {
      void subscribe();
      for (const path of failed) if (!pending.has(path)) invalidate(path);
    },
    dispose() {
      disposed = true;
      release?.();
      if (recovery) for (const stop of recovery) stop();
    },
  };
}

/** The user left the Page or Collection at `path` of the Space. */
export function closeLeftVersionGroup(
  spacePath: string,
  path: string,
): Promise<void> {
  return closeGitVersionGroups({ spacePaths: [spacePath], left: path });
}

/** The window lost focus: every open group of these Spaces closes. */
export function closeAllVersionGroups(spacePaths: string[]): Promise<void> {
  return closeGitVersionGroups({ spacePaths });
}
