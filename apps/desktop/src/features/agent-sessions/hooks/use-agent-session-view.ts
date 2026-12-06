import { useCallback, useEffect, useState } from "react";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { confirmedMissingAgentSessionKeys } from "../model/navigation";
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
    if (!target) return null;
    const sessionId = resolveAgentSessionId(
      target,
      state.sessions,
      state.pendingHandoffs,
    );
    return state.sessions.find((session) => session.id === sessionId) ?? null;
  });
}

/**
 * One opened session over the project catalog. Viewing never starts the
 * agent: re-entry happens only through `continueInTerminal`.
 */
export function useAgentSessionView(
  target: AgentSessionTarget,
  { focusTerminal: focusOnOpen = false }: AgentSessionOpenOptions = {},
): AgentSessionView {
  const projectPath = useAgentSessionCatalog((state) => state.projectPath);
  const catalog = useAgentSessionCatalog((state) => state.result);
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
  const loadTarget = useAgentSessionCatalog((state) => state.loadTarget);
  const reenter = useAgentSessionCatalog((state) => state.reenter);
  const observeSession = useAgentSessionCatalog(
    (state) => state.observeSession,
  );
  const closeCatalogTerminal = useAgentSessionCatalog(
    (state) => state.closeTerminal,
  );

  const sessionId = resolveAgentSessionId(target, sessions, pendingHandoffs);
  const session = sessions.find((item) => item.id === sessionId) ?? null;
  const runtime = useSessionRuntime(session?.linked);
  const reentryResult = reentryResults[sessionId] ?? null;
  const ptyId = runtime.available
    ? (session?.runtime?.ptyId ?? reentryResult?.ptyId ?? null)
    : null;
  const reentering = reenteringSessionIds.has(sessionId);

  const { sessionId: targetSessionId, launchId: targetLaunchId } = target;
  const targetKey = `${targetSessionId}\n${targetLaunchId ?? ""}`;
  const [checkedKey, setCheckedKey] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    void loadTarget({
      sessionId: targetSessionId,
      launchId: targetLaunchId,
    }).finally(() => {
      if (!cancelled) setCheckedKey(targetKey);
    });
    return () => {
      cancelled = true;
    };
  }, [loadTarget, targetKey, targetLaunchId, targetSessionId]);
  const unresolved = !session && !ptyId;
  const checking = unresolved && (checkedKey !== targetKey || runtime.pending);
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
    (unresolved && !checking && remoteAbsenceUnconfirmed);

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
