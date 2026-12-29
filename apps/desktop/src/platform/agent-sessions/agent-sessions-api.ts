import type { ProjectAddress } from "@/platform/project-copies/copies-api";
import type { SpaceInfoDto } from "@/platform/space/space-types";
import {
  invokeLinkedSession,
  invokeRuntime,
  invokeSavedNavigation,
  readLinkedSessionSource,
} from "@/platform/runtime/client";
import type {
  AgentSessionKeyDto,
  AgentSessionStatusDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { bindTerminalProject, type PanelTerminal } from "@/platform/terminal";

/** The id of the session's agent in the registry. */
export type AgentSessionSource = string;
/** The one session status vocabulary of the agent runtime (Stage 10 C10). */
export type AgentSessionStatus = AgentSessionStatusDto;
export type AgentSessionTitleSource = "cli-title" | "session-id";
export type AgentSessionScopeKind = "project" | "space";
export type AgentSessionScopeStatus = "ready" | "missing" | "broken";
export type AgentSessionScopeConfidence = "exact" | "cwd-prefix";

export interface AgentSessionRuntime {
  ptyId?: string;
  pid?: number;
  live: boolean;
  lastOutputAt?: string;
  lastInputAt?: string;
  /** The key a Svode ACP connection drives the session under. */
  acpSession?: AgentSessionKeyDto;
  /** The terminal came to the session by the approximate source of Codex. */
  approximateBinding?: boolean;
}

export interface AgentResumeCommand {
  display: string;
  program: string;
  args: string[];
  cwd?: string;
}

export interface AgentSessionCapabilities {
  canResume: boolean;
  /** The record carries the key the agent's runtime opens it under. */
  canOpenInChat: boolean;
  /** The session continues only in the agent's IDE, as a Cursor IDE chat. */
  continuesInIde?: boolean;
}

export interface AgentSessionOwner {
  machineId: string;
  participantId: string;
}

export interface LinkedSessionSourceView {
  /** No server snapshot. Only agents outside this proof can retain displayed rows. */
  confirmedWithoutSnapshot?: AgentSessionSource[];
  address: ProjectAddress;
  groupId?: string;
  originAdmission?: string;
  targetAdmission?: string;
  machineName: string;
  projectPath?: string;
  participantId?: string;
  lease?: string;
  available: boolean;
  confirmedAt?: string;
  spaces?: SpaceInfoDto[];
  capabilities?: string[];
  /** Presentation evidence only: exact linked local server source. */
  hostNativeOpen?: boolean;
  instanceId?: string;
  generation?: number;
}

export interface LinkedSessionSourceRead {
  /** Only these stores can prove that a stale row no longer exists. */
  confirmedSources?: AgentSessionSource[];
  available: boolean;
  error?: "addressDenied" | "capabilityUnavailable" | "unavailable";
  projectPath?: string;
  lease?: string;
  list?: AgentSessionsListResult;
  snapshot?: AgentSessionsListResult;
  spaces?: SpaceInfoDto[] | null;
  capabilities?: string[];
  hostNativeOpen?: boolean;
  generation?: number;
  instanceId?: string;
}

export async function getLinkedSessionSource(
  association: {
    groupId: string;
    origin: ProjectAddress;
    target: ProjectAddress;
    originAdmission?: string;
    targetAdmission?: string;
  },
  passive: boolean,
  force: boolean,
  activate = false,
): Promise<LinkedSessionSourceRead> {
  const result = await readLinkedSessionSource<LinkedSessionSourceRead>(
    association,
    passive,
    force,
    activate,
  );
  if (!passive && result.list && result.projectPath && result.lease)
    bindSessionTerminals(result.list, result.projectPath, result.lease);
  return result;
}

export interface AgentSession {
  /** Identity of the provider store; absent only in legacy/local pending rows. */
  owner?: AgentSessionOwner;
  linked?: LinkedSessionSourceView;
  sourceUnavailable?: boolean;
  sourceHadTerminal?: boolean;
  sourceConfirmedAt?: string;
  id: string;
  launchId?: string;
  source: AgentSessionSource;
  sourceSessionId: string;
  title: string;
  titleSource: AgentSessionTitleSource;
  status: AgentSessionStatus;
  /** Evidence behind the status, or why sources contradict each other. */
  statusReason?: string;
  runtime?: AgentSessionRuntime;
  projectId?: string;
  projectPath?: string;
  scopeKind: AgentSessionScopeKind;
  scopeStatus: AgentSessionScopeStatus;
  spaceId?: string;
  spacePath?: string;
  scopeConfidence: AgentSessionScopeConfidence;
  cwd?: string;
  /** Host path for display only, never an operation address. */
  cwdLabel?: string;
  machineName?: string;
  startedAt?: string;
  lastActivityAt: string;
  waitingSince?: string;
  resumeCommand?: AgentResumeCommand;
  capabilities: AgentSessionCapabilities;
  /**
   * Catalog ids of the other links of the session's conversation; a key
   * saved with one of them addresses this session.
   */
  aliasIds?: string[];
}

export type AgentSessionsListStatus = "ok" | "partial";
/**
 * `stale-snapshot`: a list saved before the app started is shown until its
 * agent's connection opens; it confirms no session missing.
 */
export type AgentSessionsCacheMode = "current" | "stale-snapshot";
export type AgentSessionSourceReportStatus =
  | "ok"
  /** The last good list is shown; the agent did not answer the latest read. */
  | "stale";
export type AgentSessionDiagnosticSeverity = "info" | "warning";

export interface TerminalAttempt {
  id: string;
  instanceId?: string;
  confirmed: boolean;
}

export interface AgentSessionsListResult {
  owner?: AgentSessionOwner;
  status: AgentSessionsListStatus;
  generatedAt: string;
  projectPath: string;
  sessions: AgentSession[];
  sources: AgentSessionSourceReport[];
  summary: AgentSessionsListSummary;
  cache: AgentSessionsCacheState;
  /**
   * Live Svode terminals of the project where an agent whose catalogue is
   * its ACP list runs, yet no listed session of that agent runs in them.
   */
  agentTerminalsWithoutSession?: string[];
  pendingTerminals?: (PanelTerminal & { linked?: LinkedSessionSourceView })[];
  terminalInstanceId?: string;
  terminalResolution?: { id: string; ptyId: string | null };
  linkedSources?: LinkedSessionSourceView[];
  /** Complete or partial exact-source results, never an aggregate absence proof. */
  sourceLists?: AgentSessionsListResult[];
}

export interface AgentSessionsListSummary {
  returnedSessions: number;
  unresolvedCandidates: number;
  incompleteCandidates: number;
}

export interface AgentSessionsCacheState {
  mode: AgentSessionsCacheMode;
}

export interface AgentSessionsHotStatusResult {
  owner?: AgentSessionOwner;
  generatedAt: string;
  projectPath: string;
  sessions: AgentSession[];
  checkedSessions: number;
  updatedSessions: number;
  skippedSessions: number;
}

/** One agent's session list: its ACP `session/list`. */
export interface AgentSessionSourceReport {
  source: AgentSessionSource;
  status: AgentSessionSourceReportStatus;
  /** When the shown list was read. */
  readAt?: string;
  durationMs?: number;
  counts: AgentSessionSourceCounts;
  diagnostics: AgentSessionDiagnostic[];
}

export interface AgentSessionSourceCounts {
  recordsRead: number;
  candidates: number;
  returnedSessions: number;
  unresolvedCandidates: number;
  incompleteCandidates: number;
}

export interface AgentSessionDiagnostic {
  severity: AgentSessionDiagnosticSeverity;
  code: string;
  message: string;
}

export type AgentSessionReentryMode =
  | "focused-managed-pty"
  | "spawned-resume-pty"
  | "error";

export type AgentSessionReentryErrorCode =
  | "terminal-unavailable"
  | "cli-not-found"
  | "cwd-not-accessible"
  | "resume-unavailable"
  | "writer-active"
  | "external-active"
  | "unknown";

export interface AgentSessionReentryError {
  code: AgentSessionReentryErrorCode;
  message: string;
}

export interface AgentSessionReentryResult {
  mode: AgentSessionReentryMode;
  sessionId: string;
  ptyId?: string;
  command?: AgentResumeCommand;
  cwd?: string;
  error?: AgentSessionReentryError;
}

function bindSessionTerminals<
  T extends { sessions: AgentSession[]; pendingTerminals?: PanelTerminal[] },
>(result: T, projectPath: string, lease?: string): T {
  for (const row of result.sessions) {
    if (row.runtime?.ptyId)
      bindTerminalProject(row.runtime.ptyId, projectPath, lease);
  }
  for (const pending of result.pendingTerminals ?? [])
    bindTerminalProject(pending.ptyId, projectPath, lease);
  return result;
}

export function listAgentSessions(
  projectPath: string,
  terminalAttempt?: TerminalAttempt,
): Promise<AgentSessionsListResult> {
  return invokeRuntime<AgentSessionsListResult>("agent_sessions_list", {
    projectPath,
    ...(terminalAttempt && { terminalAttempt }),
  }).then((result) => bindSessionTerminals(result, projectPath));
}

/**
 * The sessions of a project no window works with, from the lists Desktop
 * holds and the ones saved in the project: no agent connection starts and
 * the project is not repaired or written.
 */
export function listSavedAgentSessions(
  projectPath: string,
): Promise<AgentSessionsListResult> {
  return invokeSavedNavigation<AgentSessionsListResult>("agent_sessions_list_saved", {
    projectPath,
  });
}

export interface RoutineCatalogScope {
  routineRunId: string;
  spaceId: string;
  ownerPath: string;
  ownerKind: "registered_space" | "collection_directory";
}

export interface RoutineCatalogTarget extends RoutineCatalogScope {
  sessionId: string;
  launchId: string;
}

export function refreshAgentSessions(
  projectPath: string,
  routineTarget?: RoutineCatalogTarget,
  terminalAttempt?: TerminalAttempt,
): Promise<AgentSessionsListResult> {
  return invokeRuntime<AgentSessionsListResult>("agent_sessions_refresh", {
    projectPath,
    ...(terminalAttempt && { terminalAttempt }),
    ...(routineTarget && { routineTarget }),
  }).then((result) => bindSessionTerminals(result, projectPath));
}

/**
 * A Sessions collection opened: the catalogue connections of agents that
 * list their sessions over ACP start and stay until the hold is released.
 */
export function holdAgentSessionCatalog(lease?: string): Promise<number> {
  return lease
    ? invokeLinkedSession<number>(lease, "agent_sessions_hold_catalog")
    : invokeRuntime<number>("agent_sessions_hold_catalog");
}

export function releaseAgentSessionCatalog(
  hold: number,
  lease?: string,
): Promise<void> {
  return lease
    ? invokeLinkedSession<void>(lease, "agent_sessions_release_catalog", {
        hold,
      })
    : invokeRuntime<void>("agent_sessions_release_catalog", { hold });
}

/**
 * An explicit refresh or a return to the foreground: starts the catalogue
 * connections an open collection needs; without one it starts nothing.
 */
export function raiseAgentSessionCatalog(lease?: string): Promise<void> {
  return lease
    ? invokeLinkedSession<void>(lease, "agent_sessions_raise_catalog")
    : invokeRuntime<void>("agent_sessions_raise_catalog");
}

export function hotStatusAgentSessions(
  projectPath: string,
  sessionIds: string[],
  lease?: string,
): Promise<AgentSessionsHotStatusResult> {
  if (lease)
    return invokeLinkedSession<AgentSessionsHotStatusResult>(
      lease,
      "agent_sessions_hot_status",
      { projectPath, sessionIds },
    ).then((result) => bindSessionTerminals(result, projectPath, lease));
  return invokeRuntime<AgentSessionsHotStatusResult>(
    "agent_sessions_hot_status",
    {
      projectPath,
      sessionIds,
    },
  ).then((result) => bindSessionTerminals(result, projectPath));
}

export function reenterAgentSession(
  projectPath: string,
  sessionId: string,
  lease?: string,
): Promise<AgentSessionReentryResult> {
  const call = lease
    ? invokeLinkedSession<AgentSessionReentryResult>(
        lease,
        "agent_sessions_reenter",
        { projectPath, sessionId },
      )
    : invokeRuntime<AgentSessionReentryResult>("agent_sessions_reenter", {
        projectPath,
        sessionId,
      });
  return call.then((result) => {
    if (result.ptyId) bindTerminalProject(result.ptyId, projectPath, lease);
    return result;
  });
}
