import {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
import {
  listenProjectConnection,
  listenRuntimeRefresh,
  listenScopedSignal,
} from "@/platform/runtime/signals";
import { pathKey } from "@/shared/lib/local-paths";
import { useGitStore } from "../model";

/** A passive Space interest covers both file changes and commits. Recovery
 * stays subscribed even when the owner refuses that interest. */
export function watchGitStatus(
  project: string,
  space: string,
  owner: string,
  read: () => Promise<void>,
) {
  const session = getActiveCopySession();
  const projectKey = pathKey(project);
  const spaceKey = pathKey(space);
  const git = useGitStore.getState();
  let disposed = false;
  let offline = false;
  let release: (() => void) | undefined;
  let recovery: (() => void)[] | undefined;
  let subscribing: Promise<void> | undefined;
  let refreshedDuringSubscribe = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const current = () => !disposed && session === getActiveCopySession();

  function changed(debounce: boolean) {
    if (!current() || !release || offline) return;
    clearTimeout(timer);
    git.invalidateStatus(space, "changed");
    if (debounce && !useGitStore.getState().statusPending[space]) {
      timer = setTimeout(() => void refresh(), 500);
    } else void refresh();
  }

  async function subscribe() {
    refreshedDuringSubscribe = false;
    try {
      if (!recovery) {
        const listeners = await Promise.allSettled([
          listenRuntimeRefresh(({ projectPath, spaces }) => {
            if (!current() || pathKey(projectPath) !== projectKey) return;
            if (
              spaceKey !== projectKey &&
              !spaces.some((path) => pathKey(path) === spaceKey)
            )
              return;
            offline = false;
            if (subscribing) refreshedDuringSubscribe = true;
            git.invalidateStatus(space, "refresh");
            void refresh();
          }),
          listenProjectConnection(({ projectPath, status }) => {
            if (!current() || pathKey(projectPath) !== projectKey) return;
            // Hydration sends refresh after re-establishing the interest.
            if (status.phase === "connected" || status.phase === "restarted") {
              const retry = offline && !release;
              offline = false;
              if (retry) {
                if (subscribing) refreshedDuringSubscribe = true;
                void refresh();
              }
              return;
            }
            offline = true;
            clearTimeout(timer);
            git.invalidateStatus(space, "unavailable");
          }),
        ]);
        const stops = listeners.flatMap((result) =>
          result.status === "fulfilled" ? [result.value] : [],
        );
        if (!current() || stops.length !== listeners.length) {
          for (const stop of stops) stop();
          if (current()) git.invalidateStatus(space, "unavailable");
          return;
        }
        recovery = stops;
      }
      if (offline) return;
      const stop = await listenScopedSignal(
        { kind: "space", project, space },
        (signal) => {
          if (
            signal.name === "space:dirty" &&
            pathKey(signal.payload.space) === spaceKey
          )
            changed(true);
          if (
            signal.name === "git:committed" &&
            pathKey(signal.payload.spacePath) === spaceKey
          )
            changed(false);
        },
      );
      if (!current()) return stop();
      release = stop;
      if (!offline) await read();
    } catch {
      if (current() && !refreshedDuringSubscribe)
        git.invalidateStatus(space, "unavailable");
    } finally {
      subscribing = undefined;
      // A refresh can overtake a rejection from the old channel.
      if (current() && !offline && !release && refreshedDuringSubscribe)
        void refresh();
    }
  }

  function refresh(): Promise<void> {
    clearTimeout(timer);
    if (!current()) return Promise.resolve();
    // Explicit retry can reach a recovered owner before its notification.
    // Without a confirmed interest it must first acquire one.
    offline = false;
    if (useGitStore.getState().statusErrors[space])
      git.invalidateStatus(space, "refresh");
    if (release) return read();
    return (subscribing ??= subscribe());
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    clearTimeout(timer);
    stopSession();
    release?.();
    for (const stop of recovery ?? []) stop();
    git.invalidateStatus(space, "refresh");
  }

  const stopSession = subscribeActiveCopySession(dispose);
  git.invalidateStatus(space, "refresh", owner);
  void refresh();
  return { refresh, dispose, current };
}
