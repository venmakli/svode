import { invokeRuntime } from "@/platform/runtime/client";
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

export interface AgentSession {
  /** Identity of the provider store; absent only in legacy/local pending rows. */
  owner?: AgentSessionOwner;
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
  pendingTerminals?: PanelTerminal[];
  terminalInstanceId?: string;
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
>(result: T, projectPath: string): T {
  for (const row of result.sessions) {
    if (row.runtime?.ptyId) bindTerminalProject(row.runtime.ptyId, projectPath);
  }
  for (const pending of result.pendingTerminals ?? [])
    bindTerminalProject(pending.ptyId, projectPath);
  return result;
}

export function listAgentSessions(
  projectPath: string,
): Promise<AgentSessionsListResult> {
  return invokeRuntime<AgentSessionsListResult>("agent_sessions_list", {
    projectPath,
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
  return invokeRuntime<AgentSessionsListResult>("agent_sessions_list_saved", {
    projectPath,
  }).then((result) => bindSessionTerminals(result, projectPath));
}

export function refreshAgentSessions(
  projectPath: string,
): Promise<AgentSessionsListResult> {
  return invokeRuntime<AgentSessionsListResult>("agent_sessions_refresh", {
    projectPath,
  }).then((result) => bindSessionTerminals(result, projectPath));
}

/**
 * A Sessions collection opened: the catalogue connections of agents that
 * list their sessions over ACP start and stay until the hold is released.
 */
export function holdAgentSessionCatalog(): Promise<number> {
  return invokeRuntime<number>("agent_sessions_hold_catalog");
}

export function releaseAgentSessionCatalog(hold: number): Promise<void> {
  return invokeRuntime<void>("agent_sessions_release_catalog", { hold });
}

/**
 * An explicit refresh or a return to the foreground: starts the catalogue
 * connections an open collection needs; without one it starts nothing.
 */
export function raiseAgentSessionCatalog(): Promise<void> {
  return invokeRuntime<void>("agent_sessions_raise_catalog");
}

export function hotStatusAgentSessions(
  projectPath: string,
  sessionIds: string[],
): Promise<AgentSessionsHotStatusResult> {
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
): Promise<AgentSessionReentryResult> {
  return invokeRuntime<AgentSessionReentryResult>("agent_sessions_reenter", {
    projectPath,
    sessionId,
  }).then((result) => {
    if (result.ptyId) bindTerminalProject(result.ptyId, projectPath);
    return result;
  });
}
