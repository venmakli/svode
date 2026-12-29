import { useCallback, useEffect, useState } from "react";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { confirmedMissingAgentSessionKeys } from "../model/navigation";
import { isPendingSessionId } from "../model/pending";
import { hasCompleteLocalSessionRead } from "../model/session-source";
import { useSessionRuntime } from "./use-session-runtime";
import {
  openSessionCwdInExternalTerminal,
  type AgentSessionReentryResult,
} from "../api";
import { commandDisplay } from "../lib";
import {
  isAgentTurnActive,
  resolveAgentSessionId,
  type AgentSession,
  type AgentSessionOpenOptions,
  type AgentSessionTarget,
} from "../model";
import { useAgentSessionCatalog } from "./use-agent-session-catalog";

export interface AgentSessionView {
  /** Catalog id the target resolves to after identity handoffs. */
  sessionId: string;
  projectPath: string | null;
  terminalsSupported: boolean;
  session: AgentSession | null;
  ptyId: string | null;
  reentryResult: AgentSessionReentryResult | null;
  reentering: boolean;
  /** The target is not listed yet and no list since opening has been read. */
  checking: boolean;
  missing: boolean;
  unavailable: boolean;
  /** Resets the chat if a different owner lists the same Routine session id. */
  routineAdmission?: number;
  localSourceUnavailable: boolean;
  retryUnavailable: () => void;
  /** The terminal shown for this session has ended while it was viewed. */
  terminalFinished: boolean;
  /** Focus belongs in the terminal: the user asked to continue there. */
  focusTerminal: boolean;
  /** An agent works or waits for the user, so closing its terminal interrupts it. */
  agentBusy: boolean;
  resumeCommand: string | null;
  externalTerminalCwd: string | null;
  continueInTerminal: () => void;
  closeTerminal: () => Promise<void>;
  openExternalTerminal: () => Promise<void>;
}

/** Resolves an already listed target without loading or observing it. */
export function useResolvedAgentSession(
  target: AgentSessionTarget | null,
): AgentSession | null {
  return useAgentSessionCatalog((state) => {
    if (!target || (target.routine && target.routine.projectPath !== state.projectPath)) return null;
    const sessionId = resolveAgentSessionId(
      target,
      state.sessions,
      state.pendingHandoffs,
    );
    return state.sessions.find((session) => session.id === sessionId) ?? null;
  });
}

interface TargetCheck {
  key: string;
  target: AgentSessionTarget;
  pending: boolean;
  shown: AgentSession | null;
  exact: boolean;
}

/** Only this open chat can keep its row while the catalogue checks a gap. */
function useSessionTarget(
  target: AgentSessionTarget,
  projectPath: string | null,
  listed: AgentSession | null,
  runtime: ReturnType<typeof useSessionRuntime>,
  chatOpen: boolean,
) {
  const loadTarget = useAgentSessionCatalog((state) => state.loadTarget);
  const routine = Boolean(target.routine && target.launchId);
  const admitted = !routine || (
    chatOpen && target.routine?.projectPath === projectPath &&
    runtime.available && !runtime.pending
  );
  const admission = useAgentSessionCatalog((state) => routine ? state.targetAdmission : undefined);
  const exact = useAgentSessionCatalog((state) =>
    Boolean(routine && listed && state.targetOnlyIds.has(listed.id)),
  );
  const [retry, setRetry] = useState(0);
  const key = JSON.stringify([
    projectPath, target.sessionId, target.launchId, target.routine, retry,
    admission, admitted, routine ? runtime.epoch : null,
  ]);
  const initial: TargetCheck = { key, target, pending: admitted, shown: null, exact: false };
  const [check, setCheck] = useState(initial);
  const retain = routine && admitted && !listed?.linked && !listed?.sourceUnavailable;
  // Capture the row before rendering children so the first omission cannot
  // unmount the chat. Only another full listing arms the next automatic read.
  if (check.key !== key) {
    setCheck(initial);
  } else if (listed && retain && (listed !== check.shown || exact !== check.exact)) {
    setCheck({ ...check, shown: listed, exact });
  } else if (!retain && check.shown) {
    setCheck({ ...check, shown: null, exact: false });
  } else if (!listed && check.shown && !check.exact && !check.pending) {
    setCheck({ ...check, pending: true });
  }

  const { key: checkKey, target: request, pending } = check;
  useEffect(() => {
    if (!pending) return;
    const opening = new AbortController();
    void loadTarget(request, opening.signal).finally(() => {
      if (opening.signal.aborted) return;
      setCheck((current) => current.key === checkKey
        ? { ...current, pending: false, shown: null }
        : current);
    });
    return () => opening.abort();
  }, [loadTarget, checkKey, request, pending]);

  return {
    session: listed ?? (retain && check.key === key ? check.shown : null),
    pending,
    routineAdmission: admission,
    retryRoutineTarget: target.routine && target.routine.projectPath === projectPath
      ? () => setRetry((current) => current + 1)
      : undefined,
  };
}

/**
 * One opened session over the project catalog. An explicit Routine link
 * may refresh its own provider catalogue; viewing does not re-enter a session.
 */
export function useAgentSessionView(
  target: AgentSessionTarget,
  { focusTerminal: focusOnOpen = false, chatOpen = true }:
    AgentSessionOpenOptions & { chatOpen?: boolean } = {},
): AgentSessionView {
  const projectPath = useAgentSessionCatalog((state) => state.projectPath);
  const catalog = useAgentSessionCatalog((state) => state.result);
  const refresh = useAgentSessionCatalog((state) => state.load);
  const reading = useAgentSessionCatalog((state) => state.loading || state.refreshing);
  const catalogError = useAgentSessionCatalog((state) => state.error);
  const sessions = useAgentSessionCatalog((state) => state.sessions);
  const pendingHandoffs = useAgentSessionCatalog(
    (state) => state.pendingHandoffs,
  );
  const reentryResults = useAgentSessionCatalog(
    (state) => state.reentryResults,
  );
  const reenteringSessionIds = useAgentSessionCatalog(
    (state) => state.reenteringSessionIds,
  );
  const reenter = useAgentSessionCatalog((state) => state.reenter);
  const observeSession = useAgentSessionCatalog(
    (state) => state.observeSession,
  );
  const closeCatalogTerminal = useAgentSessionCatalog(
    (state) => state.closeTerminal,
  );

  const wrongRoutineProject = Boolean(target.routine && target.routine.projectPath !== projectPath);
  const resolvedId = wrongRoutineProject
    ? target.sessionId
    : resolveAgentSessionId(target, sessions, pendingHandoffs);
  const row = wrongRoutineProject
    ? null
    : (sessions.find((item) => item.id === resolvedId) ?? null);
  const runtime = useSessionRuntime(row?.linked);
  const { session, pending, routineAdmission, retryRoutineTarget } = useSessionTarget(
    target, projectPath, row, runtime, chatOpen,
  );
  const sessionId = session?.id ?? resolvedId;
  const reentryResult = wrongRoutineProject ? null : (reentryResults[sessionId] ?? null);
  const ptyId = runtime.available
    ? (session?.runtime?.ptyId ?? reentryResult?.ptyId ?? null)
    : null;
  const reentering = reenteringSessionIds.has(sessionId);

  const unresolved = !session && !ptyId;
  const localTarget =
    !runtime.remote &&
    !target.routine &&
    !session?.linked &&
    !isRemoteCopyKey(target.sessionId) &&
    !isPendingSessionId(sessionId);
  const checking = unresolved && (pending || runtime.pending || (localTarget && reading));
  const localAbsenceUnconfirmed =
    localTarget && unresolved &&
    (!runtime.available ||
      catalogError !== null ||
      !catalog ||
      !hasCompleteLocalSessionRead(catalog, sessionId));
  const remoteAbsenceUnconfirmed =
    runtime.remote &&
    (!runtime.available ||
      catalogError !== null ||
      !catalog ||
      !(catalog.sourceLists ?? [catalog]).some(
        (result) =>
          confirmedMissingAgentSessionKeys(result, [
            { kind: "session", sessionId: target.sessionId },
          ]).length > 0,
      ));
  const unavailable =
    Boolean(
      session?.sourceUnavailable || (session?.linked && !runtime.available),
    ) ||
    (unresolved &&
      !checking &&
      (Boolean(target.routine) || remoteAbsenceUnconfirmed || localAbsenceUnconfirmed));

  const listed = session !== null;
  useEffect(() => {
    if (!listed) return;
    return observeSession(sessionId);
  }, [listed, observeSession, sessionId]);

  const [attachedPtyId, setAttachedPtyId] = useState<string | null>(null);
  if (ptyId && ptyId !== attachedPtyId) setAttachedPtyId(ptyId);
  const terminalFinished = !ptyId && attachedPtyId !== null;
  const [focusTerminal, setFocusTerminal] = useState(focusOnOpen);

  const continueInTerminal = useCallback(() => {
    if (!session || !runtime.available || !runtime.terminalsSupported) return;
    setAttachedPtyId(null);
    setFocusTerminal(true);
    if (projectPath) void reenter(session, projectPath);
  }, [
    reenter,
    session,
    projectPath,
    runtime.available,
    runtime.terminalsSupported,
  ]);

  const closeTerminal = useCallback(async () => {
    if (!ptyId) return;
    await closeCatalogTerminal(sessionId, ptyId, session ?? undefined);
  }, [closeCatalogTerminal, ptyId, sessionId, session]);

  const externalTerminalCwd = isRemoteCopyKey(session?.projectPath)
    ? null
    : (reentryResult?.cwd ??
      reentryResult?.command?.cwd ??
      session?.resumeCommand?.cwd ??
      session?.cwd ??
      null);
  const openExternalTerminal = useCallback(async () => {
    if (!externalTerminalCwd || !session) return;
    await openSessionCwdInExternalTerminal(externalTerminalCwd, session);
  }, [externalTerminalCwd, session]);

  return {
    sessionId,
    projectPath,
    terminalsSupported: runtime.terminalsSupported,
    session,
    ptyId,
    reentryResult,
    reentering,
    checking,
    missing: unresolved && !checking && !unavailable,
    unavailable,
    routineAdmission,
    localSourceUnavailable: localTarget && runtime.connected,
    retryUnavailable: retryRoutineTarget ??
      (() => void refresh({ force: true, activateLinked: !localTarget })),
    terminalFinished,
    focusTerminal,
    agentBusy: Boolean(session && isAgentTurnActive(session)),
    resumeCommand:
      reentryResult?.command?.display ??
      (session ? commandDisplay(session) : null),
    externalTerminalCwd,
    continueInTerminal,
    closeTerminal,
    openExternalTerminal,
  };
}
