import { createStore, type StoreApi } from "zustand/vanilla";
import { savedProjectAccessDenied } from "@/platform/runtime/saved-project-error";
import {
  RuntimeCreationNeedsCheck,
  RuntimeOutcomeUnknownError,
  RuntimeCopySupersededError,
} from "@/platform/runtime/client";
import type {
  AgentSessionReentryResult,
  AgentSessionsHotStatusResult,
  AgentSessionsListResult,
  RoutineCatalogTarget,
  TerminalAttempt,
} from "../api";
import {
  buildPendingAgentSession,
  findMatchingSessionForPendingTerminal,
  findSessionBoundToPendingTerminal,
  isPendingSessionId,
  pendingSessionId,
  type PendingAgentSessionTerminal,
} from "./pending";
import { agentSessionHasId, resolveAgentSessionId, type AgentSessionTarget } from "./target";
import { liveTerminalPtyId } from "./terminal-follow";
import type { AgentSession, AgentSessionScopeGroup } from "./types";

/** Never let a stale linked-row callback acquire a newer or unrelated route. */
function sameLinkedAdmission(row: AgentSession | undefined, expected: AgentSession) {
  if (!expected.linked && !row?.linked) return true;
  return !!row && !!row.linked && !!expected.linked &&
    row.owner?.participantId === expected.owner?.participantId &&
    row.linked.groupId === expected.linked.groupId &&
    row.linked.address.machineId === expected.linked.address.machineId &&
    row.linked.address.projectId === expected.linked.address.projectId &&
    row.linked.originAdmission === expected.linked.originAdmission &&
    row.linked.targetAdmission === expected.linked.targetAdmission &&
    row.linked.lease === expected.linked.lease &&
    row.linked.available && !row.sourceUnavailable;
}

/** A managed terminal linked to the session its agent CLI runs. */
export interface AgentSessionTerminalRegistration {
  projectPath: string;
  ptyId: string;
  agentSessionId: string;
}

/** Backend and terminal effects the project session catalog depends on. */
export interface AgentSessionCatalogApi {
  list: (projectPath: string, terminalAttempt?: TerminalAttempt) => Promise<AgentSessionsListResult>;
  refresh: (
    projectPath: string,
    activateLinked?: boolean,
    routineTarget?: RoutineCatalogTarget,
    terminalAttempt?: TerminalAttempt,
  ) => Promise<AgentSessionsListResult>;
  /** Starts the catalogue connections an open collection needs. */
  raiseCatalog: () => Promise<void>;
  hotStatus: (
    projectPath: string,
    sessionIds: string[],
  ) => Promise<AgentSessionsHotStatusResult>;
  reenter: (
    projectPath: string,
    sessionId: string,
    session: AgentSession,
  ) => Promise<AgentSessionReentryResult>;
  spawnTerminal: (
    cwd: string,
    projectPath: string,
    title: string,
    attemptId: string,
  ) => Promise<SpawnedSessionTerminal>;
  closeTerminal: (ptyId: string) => Promise<void>;
  /**
   * Makes the terminal the backend surface and writer of the session, so
   * the read-model reports it as the session runtime.
   */
  registerTerminal: (
    registration: AgentSessionTerminalRegistration,
  ) => Promise<void>;
  errorMessage: (error: unknown) => string;
}

interface SpawnedSessionTerminal {
  ptyId: string;
  cwd: string;
  createdAt?: string;
  live?: boolean;
  attemptId?: string;
}

interface PendingSpawnAttempt {
  id: string;
  promise?: Promise<string | null>;
  uncertain?: unknown;
  instanceId?: string;
}

function unresolvedSpawn(error: unknown) {
  return (
    error instanceof RuntimeCreationNeedsCheck ||
    error instanceof RuntimeOutcomeUnknownError ||
    error instanceof RuntimeCopySupersededError
  );
}

export interface AgentSessionCatalogLoadOptions {
  /** A pending read started on the old connection cannot reconcile the new one. */
  afterReconnect?: boolean;
  force?: boolean;
  /** Only an explicit Collection Refresh or unavailable-source Retry may
   * admit an unopened linked local project. Poll and automatic force reads
   * are not user admission. */
  activateLinked?: boolean;
}

export interface AgentSessionCatalogState {
  projectPath: string | null;
  /** Invalidates open targets even when another participant uses the same path. */
  targetAdmission: number;
  /** Rows proved by an exact read since the last full list. */
  targetOnlyIds: ReadonlySet<string>;
  result: AgentSessionsListResult | null;
  /** Listed sessions, followed by pending sessions. */
  sessions: AgentSession[];
  loading: boolean;
  refreshing: boolean;
  error: string | null;
  accessDenied?: boolean;
  /** Completion time of the last successful full list, in epoch ms. */
  listedAt: number | null;
  /** New-session terminals the read-model does not list as a session runtime yet. */
  pendingTerminals: PendingAgentSessionTerminal[];
  /** Pending session id → canonical session id its terminal became the runtime of. */
  pendingHandoffs: Record<string, string>;
  /**
   * Live terminals the latest read lists at no session, as while the agent
   * in one has gone on to a session the catalog has not read yet (DF-163
   * R3); each stays with the last session the read-model listed it at.
   */
  unlistedTerminalPtyIds: ReadonlySet<string>;
  reentryResults: Record<string, AgentSessionReentryResult>;
  reenteringSessionIds: ReadonlySet<string>;
  /** Session ids a consumer keeps under hot status while it shows them. */
  observedSessionIds: Record<string, number>;
  /** Consumers that need the accelerated full-list refresh while visible. */
  fastRefreshDemand: number;

  setProject: (projectPath: string | null) => void;
  load: (options?: AgentSessionCatalogLoadOptions) => Promise<void>;
  /**
   * An explicit refresh or a return to the foreground: starts the agent
   * connections an open Sessions collection needs. Polls never call it.
   */
  raiseCatalog: () => void;
  /** Loads until a list that started after the call has been read for the target. */
  loadTarget: (target: AgentSessionTarget, signal?: AbortSignal) => Promise<void>;
  loadHotStatus: (sessionIds: string[]) => Promise<void>;
  reenter: (session: AgentSession, expectedProject?: string) => Promise<void>;
  openNewSessionTerminal: (
    scope: AgentSessionScopeGroup,
    title: string,
  ) => Promise<string | null>;
  closeTerminal: (sessionId: string, ptyId: string, expected?: AgentSession) => Promise<void>;
  /** Forgets a session terminal whose process has exited. */
  releaseTerminal: (ptyId: string) => void;
  observeSession: (sessionId: string) => () => void;
  requestFastRefresh: () => () => void;
}

export type AgentSessionCatalogStore = StoreApi<AgentSessionCatalogState>;

type CatalogData = Omit<
  AgentSessionCatalogState,
  | "setProject"
  | "load"
  | "raiseCatalog"
  | "loadTarget"
  | "loadHotStatus"
  | "reenter"
  | "openNewSessionTerminal"
  | "closeTerminal"
  | "releaseTerminal"
  | "observeSession"
  | "requestFastRefresh"
>;

const EMPTY_SET: ReadonlySet<string> = new Set();

function emptyCatalogData(projectPath: string | null): CatalogData {
  return {
    projectPath,
    targetAdmission: 0,
    targetOnlyIds: EMPTY_SET,
    result: null,
    sessions: [],
    loading: false,
    refreshing: false,
    error: null,
    accessDenied: false,
    listedAt: null,
    pendingTerminals: [],
    pendingHandoffs: {},
    unlistedTerminalPtyIds: EMPTY_SET,
    reentryResults: {},
    reenteringSessionIds: EMPTY_SET,
    observedSessionIds: {},
    fastRefreshDemand: 0,
  };
}

function pendingFromList(
  result: AgentSessionsListResult,
  previous: PendingAgentSessionTerminal[],
  projectPath: string,
  concurrentSpawn: boolean,
): PendingAgentSessionTerminal[] {
  if (!result.pendingTerminals) return previous;
  const restored = result.pendingTerminals
    .filter(
      (item) =>
        item.live &&
        (!item.sessionBound ||
          result.sessions.some(
            (row) => row.runtime?.live && row.runtime.ptyId === item.ptyId,
          )),
    )
    .map((item): PendingAgentSessionTerminal => {
      const originPath=item.linked?.projectPath??projectPath;
      const scopeId = item.spaceId ?? originPath;
      const kind = item.spaceId === null ? "project" : "space";
      return {
        id: pendingSessionId(item.ptyId),
        ptyId: item.ptyId,
        title: item.name,
        linked:item.linked,
        cwd: item.cwd,
        createdAt: item.createdAt,
        scope: {
          id: scopeId,
          kind,
          scopeId,
          name: item.name,
          icon: null,
          path: item.cwd,
          status: "ready",
        },
      };
    });
  const known = new Set(restored.map((item) => item.ptyId));
  for (const item of previous) {
    if (
      !known.has(item.ptyId) &&
      (concurrentSpawn ||
        findSessionBoundToPendingTerminal(item, result.sessions))
    )
      restored.push(item);
  }
  return restored;
}

function deriveSessions(
  result: AgentSessionsListResult | null,
  pendingTerminals: PendingAgentSessionTerminal[],
): AgentSession[] {
  return [
    ...(result?.sessions ?? []),
    ...pendingTerminals.map(buildPendingAgentSession),
  ];
}

function withSessions(
  state: AgentSessionCatalogState,
  patch: Partial<CatalogData>,
): Partial<CatalogData> {
  if (!("result" in patch) && !("pendingTerminals" in patch)) {
    return patch;
  }
  return {
    ...patch,
    sessions: deriveSessions(
      patch.result !== undefined ? patch.result : state.result,
      patch.pendingTerminals ?? state.pendingTerminals,
    ),
  };
}

function withoutKey<T>(record: Record<string, T>, key: string) {
  if (!(key in record)) return record;
  const next = { ...record };
  delete next[key];
  return next;
}

function withSetItem(set: ReadonlySet<string>, item: string, present: boolean) {
  if (set.has(item) === present) return set;
  const next = new Set(set);
  if (present) {
    next.add(item);
  } else {
    next.delete(item);
  }
  return next;
}

function withoutTerminalRuntime(
  result: AgentSessionsListResult | null,
  ptyIds: ReadonlySet<string>,
): AgentSessionsListResult | null {
  if (!result) return result;
  let changed = false;
  const sessions = result.sessions.map((session) => {
    const ptyId = session.runtime?.ptyId;
    if (!ptyId || !ptyIds.has(ptyId)) return session;
    changed = true;
    return {
      ...session,
      runtime: { ...session.runtime, ptyId: undefined, live: false },
    };
  });
  return changed ? { ...result, sessions } : result;
}

function mergeHotStatusSessions(
  current: AgentSessionsListResult,
  hotSessions: AgentSessionsListResult["sessions"],
): AgentSessionsListResult {
  if (hotSessions.length === 0) return current;

  const hotById = new Map(hotSessions.map((session) => [session.id, session]));
  let changed = false;
  const sessions = current.sessions.map((session) => {
    const hot = hotById.get(session.id);
    if (!hot) return session;
    changed = true;
    return hot;
  });

  return changed ? { ...current, sessions } : current;
}

/**
 * A new read with each live terminal of the previous one that it lists at
 * no session put back at the session it was listed at, and those terminals.
 * The agent in such a terminal went on to a session the read does not
 * name (DF-163 R3): a hot status reads only the sessions asked for, and a
 * new Claude Code session is listed only after its first prompt. The last
 * binding of the read-model stays until a read names the new session; an
 * exited or closed terminal has already left the previous read.
 */
function keepUnlistedTerminals(
  previous: AgentSessionsListResult | null,
  next: AgentSessionsListResult,
): { result: AgentSessionsListResult; unlisted: ReadonlySet<string> } {
  const listedPtyIds = new Set(next.sessions.map(liveTerminalPtyId));
  const kept = new Map<string, AgentSession>();
  for (const session of previous?.sessions ?? []) {
    const ptyId = liveTerminalPtyId(session);
    if (ptyId && !listedPtyIds.has(ptyId)) kept.set(session.id, session);
  }
  if (kept.size === 0) return { result: next, unlisted: EMPTY_SET };

  const unlisted = new Set<string>();
  const sessions = next.sessions.map((session) => {
    const last = kept.get(session.id);
    if (!last?.runtime?.ptyId || session.sourceUnavailable) return session;
    unlisted.add(last.runtime.ptyId);
    return { ...session, runtime: last.runtime };
  });
  return {
    result: unlisted.size > 0 ? { ...next, sessions } : next,
    unlisted: unlisted.size > 0 ? unlisted : EMPTY_SET,
  };
}

/**
 * Re-entry results without those whose terminal the read-model lists at
 * another session: the agent CLI in it went on to that session (DF-163 R3),
 * so the session it was resumed for no longer has it.
 */
function withoutMovedReentryTerminals(
  reentryResults: Record<string, AgentSessionReentryResult>,
  sessions: AgentSessionsListResult["sessions"],
): Record<string, AgentSessionReentryResult> {
  const ownerByPtyId = new Map<string, string>();
  for (const session of sessions) {
    const ptyId = liveTerminalPtyId(session);
    if (ptyId) ownerByPtyId.set(ptyId, session.id);
  }
  let moved = false;
  const kept = Object.fromEntries(
    Object.entries(reentryResults).filter(([sessionId, result]) => {
      const owner = result.ptyId ? ownerByPtyId.get(result.ptyId) : undefined;
      const stays = owner === undefined || owner === sessionId;
      if (!stays) moved = true;
      return stays;
    }),
  );
  return moved ? kept : reentryResults;
}

/**
 * The single frontend owner of the active project's Agent Sessions catalog:
 * the listed read-model, hot status, pending records, re-entry
 * results and managed terminals opened for sessions. Consumers read it; only
 * the refresh lifecycle decides when the full list is polled.
 */
export function createAgentSessionCatalogStore(
  api: AgentSessionCatalogApi,
  now: () => number = Date.now,
): AgentSessionCatalogStore {
  let generation = 0;
  let requestId = 0;
  let disconnectedRequest = 0;
  let listInFlight: {
    generation: number;
    requestId: number;
    activateLinked: boolean;
    promise: Promise<void>;
  } | null = null;
  let hotRequestId = 0;
  let hotInFlight: {
    generation: number;
    requestId: number;
    promise: Promise<void>;
  } | null = null;
  let reentryRequestId = 0;
  let pendingRevision = 0;
  // An unconfirmed accepted action belongs to its original project even
  // when this window changes selection. A retry reads that action only.
  const pendingSpawns = new Map<string, PendingSpawnAttempt>();
  const reentryInFlight = new Map<
    string,
    { generation: number; requestId: number; promise: Promise<void> }
  >();

  return createStore<AgentSessionCatalogState>()((set, get) => {
    const update = (patch: Partial<CatalogData>) =>
      set((state) => withSessions(state, patch));
    const isCurrentProject = (token: number, projectPath: string) =>
      generation === token && get().projectPath === projectPath;

    /**
     * Registers each pending terminal recognized as a listed session as that
     * session's backend surface; true when one was registered, so the next
     * list reports it as the session runtime.
     */
    const registerRecognizedTerminals = async (
      sessions: AgentSession[],
      pendingTerminals: PendingAgentSessionTerminal[],
      projectPath: string,
      token: number,
    ) => {
      const usedSessionIds = new Set<string>();
      let registered = false;
      for (const pending of pendingTerminals) {
        if (!isCurrentProject(token, projectPath)) return registered;
        if (findSessionBoundToPendingTerminal(pending, sessions)) continue;
        const match = findMatchingSessionForPendingTerminal(
          pending,
          sessions,
          usedSessionIds,
        );
        if (!match) continue;
        usedSessionIds.add(match.id);
        try {
          await api.registerTerminal({
            projectPath:pending.linked?.projectPath??projectPath,
            ptyId: pending.ptyId,
            agentSessionId: match.id,
          });
          registered = true;
        } catch (error) {
          // The terminal stays pending and is recognized again on the next list.
          console.warn("Failed to link a new session terminal:", error);
        }
      }
      return registered;
    };

    /** Hands each pending terminal off to the session listed with it as runtime. */
    const handOffPendingTerminals = (
      sessions: AgentSession[],
      pendingTerminals: PendingAgentSessionTerminal[],
    ): Partial<CatalogData> => {
      const { reentryResults, pendingHandoffs } = get();
      if (pendingTerminals.length === 0) return { pendingTerminals: [] };

      const remaining: PendingAgentSessionTerminal[] = [];
      let nextReentryResults = reentryResults;
      const nextHandoffs = { ...pendingHandoffs };
      let handedOff = false;

      pendingTerminals.forEach((pending) => {
        const session = findSessionBoundToPendingTerminal(pending, sessions);
        if (!session) {
          remaining.push(pending);
          return;
        }
        handedOff = true;
        nextReentryResults = withoutKey(nextReentryResults, pending.id);
        nextHandoffs[pending.id] = session.id;
      });

      if (!handedOff) return { pendingTerminals };
      return {
        pendingTerminals: remaining,
        reentryResults: nextReentryResults,
        pendingHandoffs: nextHandoffs,
      };
    };

    const load = async ({
      afterReconnect = false,
      force = false,
      activateLinked = false,
    }: AgentSessionCatalogLoadOptions = {}, terminalAttempt?: TerminalAttempt) => {
      const projectPath = get().projectPath;
      if (!projectPath) return;
      if (listInFlight?.generation === generation) {
        if (afterReconnect) {
          const token = generation;
          disconnectedRequest = listInFlight.requestId;
          await listInFlight.promise;
          if (isCurrentProject(token, projectPath)) return load();
          return;
        }
        if (!terminalAttempt && (!activateLinked || listInFlight.activateLinked)) return listInFlight.promise;
        // A pending poll must not swallow an explicit retry, and the queued
        // request may not activate a different copy after retargeting.
        const token = generation;
        await listInFlight.promise;
        if (!isCurrentProject(token, projectPath)) return;
        return load({ force: true, activateLinked }, terminalAttempt);
      }

      const token = generation;
      const currentRequestId = ++requestId;
      const pendingAtStart = pendingRevision;
      const hasResult = Boolean(get().result);
      update({
        loading: !force && !hasResult,
        refreshing: force || hasResult,
        error: null,
      });

      const current = () =>
        isCurrentProject(token, projectPath) && currentRequestId !== disconnectedRequest;
      const promise = (async () => {
        try {
          let next = force
            ? await api.refresh(projectPath, activateLinked, undefined, terminalAttempt)
            : await api.list(projectPath, terminalAttempt);
          if (!current()) return;
          let pending = pendingFromList(
            next,
            get().pendingTerminals,
            projectPath,
            pendingAtStart !== pendingRevision,
          );
          if (
            await registerRecognizedTerminals(
              next.sessions,
              pending,
              projectPath,
              token,
            )
          ) {
            if (!current()) return;
            next = await api.list(projectPath, terminalAttempt);
            if (!current()) return;
            pending = pendingFromList(
              next,
              pending,
              projectPath,
              pendingAtStart !== pendingRevision,
            );
          }
          const { result: previous, targetAdmission } = get();
          const { result, unlisted } = keepUnlistedTerminals(previous, next);
          const ownerChanged = previous && (
            previous.owner?.machineId !== next.owner?.machineId ||
            previous.owner?.participantId !== next.owner?.participantId ||
            previous.terminalInstanceId !== next.terminalInstanceId
          );
          const handoff = handOffPendingTerminals(result.sessions, pending);
          update({
            ...handoff,
            targetAdmission: ownerChanged ? targetAdmission + 1 : targetAdmission,
            targetOnlyIds: EMPTY_SET,
            reentryResults: withoutMovedReentryTerminals(
              handoff.reentryResults ?? get().reentryResults,
              result.sessions,
            ),
            result,
            unlistedTerminalPtyIds: unlisted,
            listedAt: now(),
            accessDenied: false,
          });
        } catch (error) {
          if (!current()) return;
          update({
            error: api.errorMessage(error),
            accessDenied: get().accessDenied || savedProjectAccessDenied(error),
          });
        } finally {
          if (isCurrentProject(token, projectPath)) {
            update({ loading: false, refreshing: false });
          }
          if (listInFlight?.requestId === currentRequestId) {
            listInFlight = null;
          }
        }
      })();
      listInFlight = {
        generation: token,
        requestId: currentRequestId,
        activateLinked,
        promise,
      };
      return promise;
    };

    /** Drops runtime of terminals that no longer run. */
    const forgetTerminals = (ptyIds: ReadonlySet<string>) => {
      const current = get();
      update({
        result: withoutTerminalRuntime(current.result, ptyIds),
        pendingTerminals: current.pendingTerminals.filter(
          (pending) => !ptyIds.has(pending.ptyId),
        ),
        reentryResults: Object.fromEntries(
          Object.entries(current.reentryResults).filter(
            ([, result]) => !result.ptyId || !ptyIds.has(result.ptyId),
          ),
        ),
        unlistedTerminalPtyIds: new Set(
          [...current.unlistedTerminalPtyIds].filter(
            (ptyId) => !ptyIds.has(ptyId),
          ),
        ),
      });
    };

    return {
      ...emptyCatalogData(null),

      setProject: (projectPath) => {
        if (get().projectPath === projectPath) return;
        generation += 1;
        listInFlight = null;
        hotInFlight = null;
        reentryInFlight.clear();
        const { observedSessionIds, fastRefreshDemand } = get();
        set({
          ...emptyCatalogData(projectPath),
          targetAdmission: get().targetAdmission + 1,
          observedSessionIds,
          fastRefreshDemand,
        });
      },

      load,

      raiseCatalog: () => {
        if (!get().projectPath) return;
        api.raiseCatalog().catch((error: unknown) => {
          console.error("Failed to start agent catalogue connections:", error);
        });
      },

      loadTarget: async (target, signal) => {
        const { projectPath, targetAdmission } = get();
        if (!projectPath || (target.routine && target.routine.projectPath !== projectPath)) return;
        const token = generation;
        const currentTarget = () =>
          !signal?.aborted && isCurrentProject(token, projectPath) &&
          (!target.routine || get().targetAdmission === targetAdmission);
        const listed = () => {
          const { sessions, pendingHandoffs } = get();
          const sessionId = resolveAgentSessionId(target, sessions, pendingHandoffs);
          return sessions.some((session) => session.id === sessionId);
        };
        await load();
        if (!currentTarget() || listed()) return;
        if (target.routine && target.launchId) {
          const { routineRunId, spaceId, ownerPath, ownerKind } = target.routine;
          try {
            const exact = await api.refresh(projectPath, false, {
              routineRunId,
              spaceId,
              ownerPath,
              ownerKind,
              launchId: target.launchId,
              sessionId: target.sessionId,
            });
            if (!currentTarget()) return;
            await listInFlight?.promise;
            if (!currentTarget() || listed()) return;
            const current = get().result;
            const session = exact.sessions.find((row) => agentSessionHasId(row, target.sessionId));
            if (current?.owner && exact.owner && session
              && current.owner.machineId === exact.owner.machineId
              && current.owner.participantId === exact.owner.participantId
            ) {
              // This is a one-row read, not a new complete catalogue. It
              // cannot evict other rows or change a source's missing status.
              update({
                result: { ...current, sessions: [...current.sessions, session] },
                targetOnlyIds: withSetItem(get().targetOnlyIds, session.id, true),
              });
              return;
            }
          } catch {
            // Previous peers can refuse the new intent. The ordinary route
            // remains passive and cannot establish this target's absence.
          }
          if (!currentTarget() || listed()) return;
        }
        await load();
      },

      loadHotStatus: async (sessionIds) => {
        const projectPath = get().projectPath;
        if (!projectPath || sessionIds.length === 0 || !get().result) return;
        if (listInFlight?.generation === generation)
          return listInFlight.promise;
        if (hotInFlight?.generation === generation) return hotInFlight.promise;

        const token = generation;
        const listRequestId = requestId;
        const currentHotRequestId = ++hotRequestId;
        const promise = (async () => {
          try {
            const hot = await api.hotStatus(projectPath, sessionIds);
            if (
              !isCurrentProject(token, projectPath) ||
              requestId !== listRequestId
            ) {
              return;
            }
            const current = get().result;
            if (!current) return;
            const { result, unlisted } = keepUnlistedTerminals(
              current,
              mergeHotStatusSessions(current, hot.sessions),
            );
            const known = get().unlistedTerminalPtyIds;
            update({
              result,
              reentryResults: withoutMovedReentryTerminals(
                get().reentryResults,
                result.sessions,
              ),
              unlistedTerminalPtyIds: unlisted,
            });
            // A terminal this read is the first to leave unlisted: the full
            // list may already name the session its agent went on to.
            if ([...unlisted].some((ptyId) => !known.has(ptyId))) void load();
          } catch (error) {
            console.warn("Failed to refresh agent session hot status:", error);
          } finally {
            if (hotInFlight?.requestId === currentHotRequestId) {
              hotInFlight = null;
            }
          }
        })();
        hotInFlight = {
          generation: token,
          requestId: currentHotRequestId,
          promise,
        };
        return promise;
      },

      reenter: (session, expectedProject) => {
        const projectPath = get().projectPath;
        if (
          !projectPath ||
          (expectedProject && projectPath !== expectedProject) ||
          isPendingSessionId(session.id) ||
          !sameLinkedAdmission(get().sessions.find(row=>row.id===session.id), session)
        ) {
          return Promise.resolve();
        }
        // One re-entry per session at a time: a repeated open joins it.
        const inFlight = reentryInFlight.get(session.id);
        if (inFlight?.generation === generation) return inFlight.promise;

        const token = generation;
        const currentRequestId = ++reentryRequestId;
        update({
          reentryResults: withoutKey(get().reentryResults, session.id),
          reenteringSessionIds: withSetItem(
            get().reenteringSessionIds,
            session.id,
            true,
          ),
        });

        const promise = (async () => {
          try {
            const reentry = await api.reenter(projectPath, session.id, session);
            if (!isCurrentProject(token, projectPath)) return;
            update({
              reentryResults: {
                ...get().reentryResults,
                [session.id]: reentry,
              },
            });
            void load();
          } catch (error) {
            if (!isCurrentProject(token, projectPath)) return;
            update({
              reentryResults: {
                ...get().reentryResults,
                [session.id]: {
                  mode: "error",
                  sessionId: session.id,
                  command: session.resumeCommand,
                  cwd: session.cwd,
                  error: { code: "unknown", message: api.errorMessage(error) },
                },
              },
            });
          } finally {
            if (
              reentryInFlight.get(session.id)?.requestId === currentRequestId
            ) {
              reentryInFlight.delete(session.id);
            }
            if (isCurrentProject(token, projectPath)) {
              update({
                reenteringSessionIds: withSetItem(
                  get().reenteringSessionIds,
                  session.id,
                  false,
                ),
              });
            }
          }
        })();
        reentryInFlight.set(session.id, {
          generation: token,
          requestId: currentRequestId,
          promise,
        });
        return promise;
      },

      openNewSessionTerminal: async (scope, title) => {
        const projectPath = get().projectPath;
        if (!projectPath || scope.status !== "ready") return null;
        const token = generation;
        // A new intent in another Space is independent, even within the
        // same project. Never resolve its UI action with this Space's shell.
        const attemptScope = JSON.stringify([projectPath, scope.path]);
        let attempt = pendingSpawns.get(attemptScope);
        if (attempt?.promise) return attempt.promise;
        if (attempt?.uncertain) {
          const previous = attempt;
          const recover = async () => {
            let confirmed: SpawnedSessionTerminal | undefined;
            if (previous.uncertain instanceof RuntimeCreationNeedsCheck) {
              try {
                confirmed =
                  await previous.uncertain.check<SpawnedSessionTerminal>();
              } catch (error) {
                // A proved operation failure carries domain evidence;
                // route/reconnect/read failure cannot prove non-acceptance.
                if (
                  error &&
                  typeof error === "object" &&
                  "kind" in error &&
                  isCurrentProject(token, projectPath)
                ) {
                  pendingSpawns.delete(attemptScope);
                  throw error;
                }
              }
            }
            if (!isCurrentProject(token, projectPath)) return null;
            // Do not use a list admitted before this outcome read.
            await listInFlight?.promise;
            if (!isCurrentProject(token, projectPath)) return null;
            await load({ force: true }, {
              id: previous.id,
              instanceId: previous.instanceId,
              confirmed: Boolean(confirmed),
            });
            if (!isCurrentProject(token, projectPath)) return null;
            const resolution = get().result?.terminalResolution;
            if (get().error || resolution?.id !== previous.id)
              throw previous.uncertain;
            pendingSpawns.delete(attemptScope);
            if (!resolution.ptyId) return null;
            const id = pendingSessionId(resolution.ptyId);
            return (
              get().pendingHandoffs[id] ??
              get().sessions.find(
                (row) => row.runtime?.ptyId === resolution.ptyId,
              )?.id ??
              (get().pendingTerminals.some((pending) => pending.id === id)
                ? id
                : null)
            );
          };
          previous.promise = recover().finally(() => {
            previous.promise = undefined;
          });
          return previous.promise;
        }
        attempt = {
          id: crypto.randomUUID(),
          instanceId: get().result?.terminalInstanceId,
        };
        pendingSpawns.set(attemptScope, attempt);
        const original = attempt;
        const openedAt = new Date(now()).toISOString();
        const start = async () => {
          try {
            const terminal = await api.spawnTerminal(
              scope.path,
              projectPath,
              title,
              original.id,
            );
            if (terminal.attemptId && terminal.attemptId !== original.id)
              throw new RuntimeOutcomeUnknownError(
                "Terminal creation result has a different attempt",
              );
            pendingSpawns.delete(attemptScope);
            // Switching only detaches the original accepted shell.
            if (!isCurrentProject(token, projectPath)) return null;
            if (terminal.live === false) {
              void load({ force: true });
              return null;
            }
            const id = pendingSessionId(terminal.ptyId);
            const bound =
              get().pendingHandoffs[id] ??
              get().result?.sessions.find(
                (row) => row.runtime?.ptyId === terminal.ptyId,
              )?.id;
            if (bound) return bound;
            pendingRevision += 1;
            const pending: PendingAgentSessionTerminal = {
              id,
              ptyId: terminal.ptyId,
              title,
              scope,
              cwd: terminal.cwd || scope.path,
              createdAt: terminal.createdAt ?? openedAt,
            };
            update({
              pendingTerminals: [
                ...get().pendingTerminals.filter(
                  (item) => item.ptyId !== terminal.ptyId,
                ),
                pending,
              ],
            });
            const existing = listInFlight?.promise;
            if (existing)
              void existing.then(() => {
                if (isCurrentProject(token, projectPath))
                  void load({ force: true });
              });
            else void load({ force: true });
            return pending.id;
          } catch (error) {
            if (unresolvedSpawn(error)) {
              original.uncertain = error;
              if (
                error instanceof RuntimeCreationNeedsCheck &&
                error.runtimeInstanceId
              )
                original.instanceId = error.runtimeInstanceId;
            } else pendingSpawns.delete(attemptScope);
            throw error;
          }
        };
        original.promise = start().finally(() => {
          original.promise = undefined;
        });
        return original.promise;
      },

      closeTerminal: async (sessionId, ptyId, expected) => {
        const current = get().sessions.find(row=>row.id===sessionId);
        if (expected && !sameLinkedAdmission(current, expected)) return;
        if (expected?.linked && current?.runtime?.ptyId !== ptyId &&
          get().reentryResults[sessionId]?.ptyId !== ptyId) return;
        const token = generation;
        const projectPath = get().projectPath;
        await api.closeTerminal(ptyId);
        if (!projectPath || !isCurrentProject(token, projectPath)) return;
        forgetTerminals(new Set([ptyId]));
        update({
          pendingTerminals: get().pendingTerminals.filter(
            (pending) => pending.id !== sessionId,
          ),
        });
        await load();
      },

      releaseTerminal: (ptyId) => {
        const { sessions, reentryResults } = get();
        const known =
          sessions.some((session) => session.runtime?.ptyId === ptyId) ||
          Object.values(reentryResults).some(
            (result) => result.ptyId === ptyId,
          );
        if (!known) return;
        forgetTerminals(new Set([ptyId]));
        void load();
      },

      observeSession: (sessionId) => {
        const change = (delta: number) => {
          const observed = get().observedSessionIds;
          const count = (observed[sessionId] ?? 0) + delta;
          set({
            observedSessionIds:
              count > 0
                ? { ...observed, [sessionId]: count }
                : withoutKey(observed, sessionId),
          });
        };
        change(1);
        let released = false;
        return () => {
          if (released) return;
          released = true;
          change(-1);
        };
      },

      requestFastRefresh: () => {
        set({ fastRefreshDemand: get().fastRefreshDemand + 1 });
        let released = false;
        return () => {
          if (released) return;
          released = true;
          set({ fastRefreshDemand: Math.max(0, get().fastRefreshDemand - 1) });
        };
      },
    };
  });
}
