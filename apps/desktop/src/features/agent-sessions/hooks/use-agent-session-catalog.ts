import { useEffect, useLayoutEffect, useMemo } from "react";
import { useStore } from "zustand";
import { getNavigationState } from "@/features/navigation";
import {
  closeManagedTerminalSurface,
  registerAgentTerminalSession,
  spawnManagedTerminalSurface,
  subscribeAddressedTerminalExit,
} from "@/features/terminal/session-surface";
import { getNativeErrorMessage } from "@/platform/native/errors";
import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import {
  hotStatusAgentSessions,
  listAgentSessions,
  raiseAgentSessionCatalog,
  reenterAgentSession,
  refreshAgentSessions,
  type AgentSession as ListedAgentSession,
} from "../api";
import {
  activeAgentSessions,
  agentSessionTerminalFollow,
  confirmedMissingAgentSessionKeys,
  createAgentSessionCatalogStore,
  goneAgentSessionKeys,
  retitledAgentSessionItems,
  startAgentSessionCatalogRefresh,
  type AgentSession,
  type AgentSessionCatalogRefreshEnvironment,
  type AgentSessionCatalogState,
  type AgentSessionTarget,
} from "../model";

const agentSessionCatalog = createAgentSessionCatalogStore({
  list: listAgentSessions,
  refresh: refreshAgentSessions,
  raiseCatalog: raiseAgentSessionCatalog,
  hotStatus: hotStatusAgentSessions,
  reenter: reenterAgentSession,
  spawnTerminal: spawnManagedTerminalSurface,
  closeTerminal: closeManagedTerminalSurface,
  registerTerminal: registerAgentTerminalSession,
  errorMessage: getNativeErrorMessage,
});

const browserRefreshEnvironment: AgentSessionCatalogRefreshEnvironment = {
  isVisible: () =>
    typeof document === "undefined" || document.visibilityState === "visible",
  onForegroundChange: (listener) => {
    if (typeof document === "undefined") return () => {};
    document.addEventListener("visibilitychange", listener);
    window.addEventListener("focus", listener);
    return () => {
      document.removeEventListener("visibilitychange", listener);
      window.removeEventListener("focus", listener);
    };
  },
  setInterval: (callback, delayMs) => window.setInterval(callback, delayMs),
  clearInterval: (intervalId) => window.clearInterval(intervalId),
  now: () => Date.now(),
};

/**
 * Binds the session catalog to the open project and runs its only refresh
 * lifecycle. Mount once in app composition, independent of any screen.
 */
export function useAgentSessionCatalogLifecycle(projectPath: string | null) {
  // Layout effect: passive effects of the same commit already see the project.
  useLayoutEffect(() => {
    agentSessionCatalog.getState().setProject(projectPath);
    if (!projectPath) return;
    return startAgentSessionCatalogRefresh(
      agentSessionCatalog,
      browserRefreshEnvironment,
    );
  }, [projectPath]);

  // A restored channel invalidates the host projection independently of
  // foreground visibility and the normal catalogue polling cadence.
  useEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    let release: (() => void) | undefined;
    void listenRuntimeSpaceRefresh(projectPath, () => {
      if (
        !disposed &&
        agentSessionCatalog.getState().projectPath === projectPath
      ) {
        void agentSessionCatalog.getState().load();
      }
    })
      .then((stop) => {
        if (disposed) stop();
        else release = stop;
      })
      .catch((error: unknown) => {
        if (!disposed)
          console.warn("Failed to follow runtime session refresh:", error);
      });
    return () => {
      disposed = true;
      release?.();
    };
  }, [projectPath]);

  // Two full lists in a row that confirm a session is gone remove it from
  // navigation; a listed session keeps its current title as the last known one.
  useEffect(() => {
    let missing: ReadonlySet<string> = new Set();
    return agentSessionCatalog.subscribe((state, previous) => {
      if (!state.result || state.listedAt === previous.listedAt) return;
      const navigation = getNavigationState();
      if (navigation.projectPath !== state.projectPath) return;
      const items = [...navigation.pinned, ...navigation.kept];
      const confirmed = goneAgentSessionKeys(
        missing,
        confirmedMissingAgentSessionKeys(
          state.result,
          items.map((item) => item.key),
        ),
      );
      missing = confirmed.missing;
      void navigation.forget(confirmed.gone);
      for (const item of retitledAgentSessionItems(
        items,
        state.result.sessions,
      )) {
        navigation.retitle(item).catch((error: unknown) => {
          console.error("Failed to update a session title:", error);
        });
      }
    });
  }, []);

  // An exited session terminal is no longer live for any consumer.
  useEffect(
    () =>
      subscribeAddressedTerminalExit((ptyId) =>
        agentSessionCatalog.getState().releaseTerminal(ptyId),
      ),
    [],
  );
}

export function useAgentSessionCatalog<T>(
  selector: (state: AgentSessionCatalogState) => T,
): T {
  return useStore(agentSessionCatalog, selector);
}

/** Sessions as listed by the read-model, without local pending records. */
export function useListedAgentSessions(): ListedAgentSession[] | null {
  return useStore(
    agentSessionCatalog,
    (state) => state.result?.sessions ?? null,
  );
}

/**
 * The project whose session list the catalog has read, or null before the
 * first read after a project switch.
 */
export function useAgentSessionsReadProject(): string | null {
  return useStore(agentSessionCatalog, (state) =>
    state.result ? state.projectPath : null,
  );
}

/**
 * The active sessions of the project in their Now order, pending new
 * sessions included.
 */
export function useActiveAgentSessions(): AgentSession[] {
  const sessions = useStore(agentSessionCatalog, (state) => state.sessions);
  return useMemo(() => activeAgentSessions(sessions), [sessions]);
}

/** Keeps the accelerated full-list refresh while the returned release is pending. */
export function requestAgentSessionCatalogFastRefresh(): () => void {
  return agentSessionCatalog.getState().requestFastRefresh();
}

/**
 * Calls the listener each time the read-model lists a live session terminal
 * at another session, with how the target of a surface follows it: a
 * surface showing the previous session with that terminal goes on to the
 * new one in place (DF-163 R4); null leaves any other target where it is.
 */
export function subscribeAgentSessionTerminalFollow(
  listener: (
    follow: (target: AgentSessionTarget) => AgentSessionTarget | null,
  ) => void,
): () => void {
  return agentSessionCatalog.subscribe((state, previous) => {
    if (state.projectPath !== previous.projectPath) return;
    const follow = agentSessionTerminalFollow(previous, state);
    if (follow) listener(follow);
  });
}
