import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useSyncExternalStore,
} from "react";
import { useStore } from "zustand";
import {
  useProjectCopies,
  copyChoices,
  copyAddress,
  groupForCopy,
} from "@/features/project-copies";
import { useSpace } from "@/features/space";
import {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
import { savedProjectAccessDenied } from "@/platform/runtime/saved-project-error";
import { releaseLinkedSession } from "@/platform/runtime/client";
import {
  linkedCatalogSignature,
  mergeLinkedCatalog,
  readOwnLinkedSnapshot,
  projectLinkedRow,
  type LinkedCatalogGroup,
} from "../api/linked-catalog";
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
  holdAgentSessionCatalog,
  type AgentSessionsListResult,
  type LinkedSessionSourceView,
  listAgentSessions,
  type RoutineCatalogTarget,
  type TerminalAttempt,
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

let linkedGroup:
  | { group: LinkedCatalogGroup; projectPath: string; leases: Set<string> }
  | undefined;
async function readCatalog(
  projectPath: string,
  force = false,
  activateLinked = false,
  routineTarget?: RoutineCatalogTarget,
  terminalAttempt?: TerminalAttempt,
): Promise<AgentSessionsListResult> {
  if (routineTarget) return refreshAgentSessions(projectPath, routineTarget);
  const owner = linkedGroup;
  const base = force
    ? refreshAgentSessions(projectPath, undefined, terminalAttempt)
    : listAgentSessions(projectPath, terminalAttempt);
  if (!owner || owner.projectPath !== projectPath) return base;
  return mergeLinkedCatalog(
    base.catch((error: unknown) => {
      if (savedProjectAccessDenied(error)) throw error;
      return readOwnLinkedSnapshot(owner.group, projectPath);
    }),
    owner.group,
    false,
    force,
    (source) => {
      if (linkedGroup !== owner) return false;
      if (source.lease) owner.leases.add(source.lease);
      return true;
    },
    undefined,
    agentSessionCatalog.getState().result,
    activateLinked,
  );
}

function readHotStatus(projectPath: string, sessionIds: string[]) {
  const state = agentSessionCatalog.getState();
  const ids = new Map<
    string | undefined,
    { source?: LinkedSessionSourceView; ids: string[] }
  >();
  for (const id of sessionIds) {
    const row = state.sessions.find((session) => session.id === id);
    if (!row || row.sourceUnavailable || (row.linked && (!row.linked.available || !row.linked.lease)))
      continue;
    const route = row?.linked?.lease;
    const entry = ids.get(route) ?? { source: row?.linked, ids: [] };
    entry.ids.push(id);
    ids.set(route, entry);
  }
  return Promise.allSettled(
    [...ids].map(async ([lease, { source, ids }]) => {
      const result = await hotStatusAgentSessions(
        source?.projectPath ?? projectPath,
        ids,
        lease,
      );
      if (!source) return result;
      return {
        ...result,
        sessions: result.sessions.map((row) => projectLinkedRow(row, source)),
      };
    }),
  ).then((results) => {
    const successes = results.flatMap((result) =>
      result.status === "fulfilled" ? [result.value] : [],
    );
    return {
      projectPath,
      generatedAt: new Date().toISOString(),
      sessions: successes.flatMap((result) => result.sessions),
      checkedSessions: successes.reduce((n, r) => n + r.checkedSessions, 0),
      updatedSessions: successes.reduce((n, r) => n + r.updatedSessions, 0),
      skippedSessions: 0,
    };
  });
}

function reenterSource(projectPath: string, id: string, row: AgentSession) {
  if (
    row?.linked &&
    (!row.linked.available || !row.linked.lease || !row.linked.projectPath)
  )
    return Promise.reject(new Error("Session source unavailable"));
  return reenterAgentSession(
    row?.linked?.projectPath ?? projectPath,
    id,
    row?.linked?.lease,
  );
}

const agentSessionCatalog = createAgentSessionCatalogStore({
  list: (projectPath, attempt) =>
    readCatalog(projectPath, false, false, undefined, attempt),
  refresh: (projectPath, activateLinked, routineTarget, attempt) =>
    readCatalog(projectPath, true, activateLinked, routineTarget, attempt),
  raiseCatalog: async () => {
    await Promise.allSettled([
      raiseAgentSessionCatalog(),
      ...[...(linkedGroup?.leases ?? [])].map((lease) =>
        raiseAgentSessionCatalog(lease),
      ),
    ]);
  },
  hotStatus: readHotStatus,
  reenter: reenterSource,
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
  const copyAdmission = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
    () => undefined,
  );
  const { catalog } = useProjectCopies();
  const activeRootId = useSpace((state) => state.activeRootId);
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const group = groupForCopy(catalog, activeRootId);
  const origin =
    catalog && activeRootId ? copyAddress(activeRootId, catalog) : null;
  const linked =
    group && origin && catalog && activeRootId
      ? {
          groupId: group.id,
          origin,
          admissions: group.admissions,
          choices: copyChoices(catalog, group, activeRootId, rootSpaces),
        }
      : undefined;
  const groupKey = linkedCatalogSignature(linked);
  // Layout effect: passive effects of the same commit already see the project.
  useLayoutEffect(() => {
    agentSessionCatalog.getState().setProject(null);
    agentSessionCatalog.getState().setProject(projectPath);
    if (!projectPath) return;
    const owner = linked
      ? { group: linked, projectPath, leases: new Set<string>() }
      : undefined;
    linkedGroup = owner;
    const stop = startAgentSessionCatalogRefresh(
      agentSessionCatalog,
      browserRefreshEnvironment,
    );
    return () => {
      stop();
      if (linkedGroup === owner) linkedGroup = undefined;
      for (const lease of owner?.leases ?? [])
        void releaseLinkedSession(lease).catch(() => {});
    };
    // Group membership, rather than a recreated label/list object, owns admission.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projectPath, groupKey, copyAdmission]);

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
      if (!state.result || state.projectPath !== previous.projectPath) {
        missing = new Set();
        return;
      }
      if (state.listedAt === previous.listedAt) return;
      const navigation = getNavigationState();
      if (navigation.projectPath !== state.projectPath) return;
      const items = [...navigation.pinned, ...navigation.kept];
      const confirmed = goneAgentSessionKeys(
        missing,
        (state.result.sourceLists ?? [state.result]).flatMap((result) =>
          confirmedMissingAgentSessionKeys(
            result,
            items.map((item) => item.key),
          ),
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

/** Collection holds follow each admitted source, not the window's route. */
export function useAgentSessionCatalogHold() {
  const leases = useAgentSessionCatalog((state) =>
    (state.result?.linkedSources ?? [])
      .filter((source) => source.available && source.lease)
      .map((source) => source.lease!)
      .sort()
      .join(","),
  );
  useEffect(() => {
    const releases = [
      holdAgentSessionCatalog(),
      ...leases.split(",").filter(Boolean).map(holdAgentSessionCatalog),
    ];
    return () => {
      for (const release of releases) release();
    };
  }, [leases]);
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
