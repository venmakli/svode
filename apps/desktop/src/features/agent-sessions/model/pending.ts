import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { AgentSession, AgentSessionScopeGroup } from "./types";

export const NEW_SESSION_ID_PREFIX = "new-session:";

export interface PendingAgentSessionTerminal {
  id: string;
  ptyId: string;
  title: string;
  scope: AgentSessionScopeGroup;
  cwd: string;
  createdAt: string;
  linked?:AgentSession["linked"];
}

export function pendingSessionId(ptyId: string): string {
  return `${NEW_SESSION_ID_PREFIX}${ptyId}`;
}

export function isPendingSessionId(sessionId: string): boolean {
  return sessionId.startsWith(NEW_SESSION_ID_PREFIX);
}

export function buildPendingAgentSession(
  pending: PendingAgentSessionTerminal,
): AgentSession {
  const session: AgentSession = {
    id: pending.id,
    linked:pending.linked,
    projectPath:pending.linked?.projectPath,
    machineName:pending.linked?.machineName,
    source: "unknown",
    sourceSessionId: pending.id,
    title: pending.title,
    titleSource: "session-id",
    status: { state: "unknown", source: "none", confidence: "approximate" },
    statusReason: "new managed shell waiting for a CLI agent session",
    runtime: { ptyId: pending.ptyId, live: true },
    scopeKind: pending.scope.kind,
    scopeStatus: pending.scope.status,
    scopeConfidence: "exact",
    cwd: pending.cwd,
    startedAt: pending.createdAt,
    lastActivityAt: pending.createdAt,
    capabilities: { canResume: false, canOpenInChat: false },
  };

  if (pending.scope.kind === "project") {
    session.projectPath = pending.scope.path;
  } else {
    session.spaceId = pending.scope.scopeId;
    session.spacePath = pending.scope.path;
  }

  return session;
}

/**
 * The session the read-model lists with this pending terminal as its live
 * runtime: the backend surface of the terminal now belongs to it.
 */
export function findSessionBoundToPendingTerminal(
  pending: PendingAgentSessionTerminal,
  sessions: AgentSession[],
): AgentSession | null {
  return (
    sessions.find(
      (session) =>
        session.runtime?.live && session.runtime.ptyId === pending.ptyId,
    ) ?? null
  );
}

export function findMatchingSessionForPendingTerminal(
  pending: PendingAgentSessionTerminal,
  sessions: AgentSession[],
  usedSessionIds: Set<string> = new Set(),
): AgentSession | null {
  const createdAtMs = timestampMs(pending.createdAt);
  const candidates = sessions
    .filter((session) => {
      if (usedSessionIds.has(session.id)) return false;
      if (session.source === "unknown") return false;
      if (session.runtime?.ptyId && session.runtime.ptyId !== pending.ptyId) {
        return false;
      }
      if (!sessionMatchesPendingScope(session, pending)) return false;
      if (!sessionActivityAfterPendingOpen(session, createdAtMs)) return false;
      return true;
    })
    .sort(
      (left, right) =>
        timestampMs(right.lastActivityAt) - timestampMs(left.lastActivityAt),
    );

  return candidates[0] ?? null;
}

function sessionMatchesPendingScope(
  session: AgentSession,
  pending: PendingAgentSessionTerminal,
): boolean {
  if (session.sourceUnavailable || session.linked?.lease !== pending.linked?.lease) return false;
  const sessionCwd = session.resumeCommand?.cwd ?? session.cwd;
  if (sessionCwd && !isRemoteCopyKey(sessionCwd))
    return samePath(sessionCwd, pending.cwd);

  if (pending.scope.kind !== session.scopeKind) return false;
  if (pending.scope.kind === "project") {
    return samePath(session.projectPath, pending.scope.path);
  }

  return (
    session.spaceId === pending.scope.scopeId ||
    samePath(session.spacePath, pending.scope.path)
  );
}

function sessionActivityAfterPendingOpen(
  session: AgentSession,
  createdAtMs: number,
): boolean {
  if (!Number.isFinite(createdAtMs)) return true;
  const activityMs = timestampMs(session.lastActivityAt);
  if (!Number.isFinite(activityMs)) return false;
  return activityMs >= createdAtMs - 5_000;
}

function timestampMs(value: string | undefined): number {
  if (!value) return Number.NaN;
  const timestamp = Date.parse(value);
  return Number.isFinite(timestamp) ? timestamp : Number.NaN;
}

function samePath(
  left: string | undefined,
  right: string | undefined,
): boolean {
  if (!left || !right) return false;
  return normalizePath(left) === normalizePath(right);
}

function normalizePath(path: string): string {
  return path.replaceAll("\\", "/").replace(/\/+$/, "");
}
