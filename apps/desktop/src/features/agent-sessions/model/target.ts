import {
  isRemoteCopyKey,
  remoteRelatedId,
} from "@/platform/runtime/copy-address";
import type { RoutineCatalogScope } from "../api";
import type { AgentSession } from "./types";
import { NEW_SESSION_ID_PREFIX } from "./pending";

/**
 * Whether a catalog id names the session: its own id or that of another
 * link of its conversation, such as a Hermes chain listed by its root.
 */
export function agentSessionHasId(session: AgentSession, id: string): boolean {
  const raw = isRemoteCopyKey(session.id)
    ? id
    : unqualifySessionReference(session, "catalog-session", id);
  return session.id === raw || (session.aliasIds?.includes(raw) ?? false);
}

export function sessionReference(
  session: AgentSession,
  kind: "catalog-session" | "session-launch",
  id: string,
): string {
  return session.linked && session.owner && !isRemoteCopyKey(id)
    ? `svode-remote:${JSON.stringify([session.linked.address.machineId, session.linked.address.projectId, `${kind}:${session.owner.participantId}`, id])}`
    : id;
}
function unqualifySessionReference(
  session: AgentSession,
  kind: string,
  id: string,
): string {
  if (!session.linked || !session.owner) return id;
  return (
    remoteRelatedId(
      id,
      `svode-remote:${JSON.stringify([session.linked.address.machineId, session.linked.address.projectId])}`,
      `${kind}:${session.owner.participantId}`,
    ) ?? id
  );
}
export function agentSessionHasLaunchId(
  session: AgentSession,
  id: string,
): boolean {
  return (
    session.launchId !== undefined &&
    (session.launchId === id ||
      (!isRemoteCopyKey(session.launchId) &&
        session.launchId ===
          unqualifySessionReference(session, "session-launch", id)))
  );
}

/**
 * The identity every entry point addresses a session by: its catalog id when
 * opened, plus the launch id a session of an earlier terminal launch
 * carries.
 */
export interface AgentSessionTarget {
  sessionId: string;
  launchId: string | null;
  routine?: RoutineCatalogScope & { projectPath: string };
}

/**
 * A new session draft in a host: `draftId` tells one opening from the next,
 * `spacePath` is the Space of the context it was opened from.
 */
export interface NewSessionDraftTarget {
  draftId: string;
  spacePath: string;
}

/** How an entry point opens a session. */
export interface AgentSessionOpenOptions {
  /** The user asked for the terminal, e.g. by starting a new session. */
  focusTerminal?: boolean;
}

/**
 * The catalog id a target currently resolves to. A pending terminal follows
 * the CLI session matched to its pty; a target the catalog does not list
 * follows the session that carries its launch id.
 */
export function resolveAgentSessionId(
  target: AgentSessionTarget,
  sessions: readonly AgentSession[],
  pendingHandoffs: Readonly<Record<string, string>>,
): string {
  const handedOff = pendingHandoffs[target.sessionId] ?? target.sessionId;
  const listed = sessions.find((session) =>
    agentSessionHasId(session, handedOff),
  );
  if (!listed && handedOff.startsWith(NEW_SESSION_ID_PREFIX)) {
    const ptyId = handedOff.slice(NEW_SESSION_ID_PREFIX.length);
    const bound = sessions.find(
      (session) => session.runtime?.live && session.runtime.ptyId === ptyId,
    );
    if (bound) return bound.id;
  }
  const sessionId = listed?.id ?? handedOff;
  if (!target.launchId || listed) return sessionId;
  const canonical = sessions.find((session) =>
    agentSessionHasLaunchId(session, target.launchId!),
  );
  return canonical?.id ?? sessionId;
}

export function agentSessionTargetFor(
  session: AgentSession,
): AgentSessionTarget {
  return {
    sessionId: sessionReference(session, "catalog-session", session.id),
    launchId: session.launchId
      ? sessionReference(session, "session-launch", session.launchId)
      : null,
  };
}
