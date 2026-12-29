import {
  navigationKeyId,
  type NavigationItem,
  type NavigationKey,
} from "@/features/navigation";
import {
  isRemoteCopyKey,
  remoteRelatedId,
} from "@/platform/runtime/copy-address";
import type { AgentSessionsListResult } from "../api";
import { isPendingSessionId } from "./pending";
import {
  agentSessionHasId,
  agentSessionHasLaunchId,
  sessionReference,
} from "./target";
import type { AgentSession } from "./types";

/** Navigation key of a session: its catalog id. */
export function agentSessionNavigationKey(
  session: AgentSession,
): NavigationKey {
  return {
    kind: "session",
    sessionId: sessionReference(session, "catalog-session", session.id),
  };
}

export function agentSessionNavigationItem(
  session: AgentSession,
): NavigationItem {
  return { key: agentSessionNavigationKey(session), title: session.title };
}

/**
 * The navigation item a session is pinned by, or null while it has no
 * identity to pin: a pending session before the catalog matches it, or a
 * session of an unknown source.
 */
export function pinnableAgentSessionItem(
  session: AgentSession | null,
): NavigationItem | null {
  if (!session || session.source === "unknown") return null;
  if (isPendingSessionId(session.id)) return null;
  return agentSessionNavigationItem(session);
}

function addressesSession(key: NavigationKey, session: AgentSession) {
  if (key.kind === "session") return agentSessionHasId(session, key.sessionId);
  if (key.kind === "sessionLaunch")
    return agentSessionHasLaunchId(session, key.launchId);
  return false;
}

/**
 * The catalog session a navigation key addresses, or null while the catalog
 * does not list it.
 */
export function agentSessionForNavigationKey(
  key: NavigationKey,
  sessions: readonly AgentSession[],
): AgentSession | null {
  return sessions.find((session) => addressesSession(key, session)) ?? null;
}

/**
 * Position of the session among navigation items, or -1. A launch key keeps
 * addressing the canonical session that took over its launch id.
 */
export function agentSessionNavigationIndex(
  items: NavigationItem[],
  session: AgentSession,
): number {
  return items.findIndex((item) => addressesSession(item.key, session));
}

export function sessionIdInList(
  result: AgentSessionsListResult,
  sessionId: string,
): string | null {
  return isRemoteCopyKey(result.projectPath)
    ? remoteRelatedId(
        sessionId,
        result.projectPath,
        `catalog-session:${result.owner?.participantId}`,
      )
    : isRemoteCopyKey(sessionId)
      ? result.linkedSources?.[0] && result.owner
        ? remoteRelatedId(
            sessionId,
            `svode-remote:${JSON.stringify([result.owner.machineId, result.linkedSources[0].address.projectId])}`,
            `catalog-session:${result.owner.participantId}`,
          )
        : null
      : sessionId;
}

/**
 * Session keys whose absence the full list confirms: the list is a fresh
 * read and every source it would come from was read completely. A stale,
 * partial or failed read confirms nothing.
 */
export function confirmedMissingAgentSessionKeys(
  result: AgentSessionsListResult,
  keys: NavigationKey[],
): NavigationKey[] {
  if (result.status !== "ok" || result.cache.mode === "stale-snapshot") {
    return [];
  }
  // An agent may list its origins from several sources, as Cursor does
  // (Stage 10 `07` N2): its key confirms only when every one was read.
  const sourceRead = new Map<string, boolean>();
  for (const report of result.sources) {
    sourceRead.set(
      report.source,
      (sourceRead.get(report.source) ?? true) && report.status === "ok",
    );
  }
  const everySourceRead =
    result.sources.length > 0 &&
    result.sources.every((report) => report.status === "ok");
  return keys.filter((key) => {
    if (key.kind === "session") {
      const raw = sessionIdInList(result, key.sessionId);
      if (raw === null) return false;
      const source = raw.slice(0, raw.indexOf(":"));
      return (
        sourceRead.get(source) === true &&
        !result.sessions.some(
          (session) =>
            agentSessionHasId(session, raw) || addressesSession(key, session),
        )
      );
    }
    if (key.kind === "sessionLaunch") {
      if (isRemoteCopyKey(result.projectPath)) {
        if (
          remoteRelatedId(
            key.launchId,
            result.projectPath,
            `session-launch:${result.owner?.participantId}`,
          ) === null
        )
          return false;
      } else if (
        isRemoteCopyKey(key.launchId) &&
        (!result.linkedSources?.[0] ||
          !result.owner ||
          remoteRelatedId(
            key.launchId,
            `svode-remote:${JSON.stringify([result.owner.machineId, result.linkedSources[0].address.projectId])}`,
            `session-launch:${result.owner.participantId}`,
          ) === null)
      )
        return false;
      return (
        everySourceRead &&
        !result.sessions.some((session) =>
          agentSessionHasLaunchId(session, key.launchId),
        )
      );
    }
    return false;
  });
}

/**
 * The keys confirmed missing by a list that the list before confirmed
 * missing too, with the ids of all confirmed now. A session Desktop kept
 * while a list was being read, such as that of a Routine launch (DF-210
 * R3), is missing from that list without being gone.
 */
export function goneAgentSessionKeys(
  missingBefore: ReadonlySet<string>,
  missing: readonly NavigationKey[],
): { gone: NavigationKey[]; missing: Set<string> } {
  return {
    gone: missing.filter((key) => missingBefore.has(navigationKeyId(key))),
    missing: new Set(missing.map(navigationKeyId)),
  };
}

/**
 * Pinned or kept sessions whose listed title differs from their display
 * snapshot, with the snapshot to keep: the last known title shown while
 * unavailable.
 */
export function retitledAgentSessionItems(
  items: readonly NavigationItem[],
  sessions: readonly AgentSession[],
): NavigationItem[] {
  return items.flatMap((item) => {
    const session = agentSessionForNavigationKey(item.key, sessions);
    return session && session.title !== item.title
      ? [{ key: item.key, title: session.title }]
      : [];
  });
}
