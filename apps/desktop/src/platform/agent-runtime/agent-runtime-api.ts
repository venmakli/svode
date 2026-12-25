import { isGitVersionAuthorConflict } from "@/platform/git/version-errors";
import { RuntimeCreationNeedsCheck, RuntimeOutcomeUnknownError, invokeRuntime, openRuntimeStream, invokeLinkedSession, openLinkedSessionStream } from "@/platform/runtime/client";

/** Canonical session identity: the agent's namespace plus its session id. */
export interface AgentSessionKeyDto {
  agent: string;
  namespace: "native" | "acp";
  sessionId: string;
  /** Read scope inside this session. Never part of the provider key. */
  assignment?: string;
  /** Device-local admission; never sent as a provider key. */
  lease?: string;
  projectPath?: string;
}

export type AgentConnectionStateDto =
  | "not_connected"
  | "starting"
  | "ready"
  | "degraded"
  | "closed";

export type AgentWriterStateDto = "none" | "acp" | "pty";

export type AgentStopReasonDto =
  | "end_turn"
  | "max_tokens"
  | "max_turn_requests"
  | "refusal"
  | "cancelled"
  | "error"
  | "interrupted";

export type AgentInteractionKindDto = "permission" | "question";

export type AgentSessionStatusDto = (
  | { state: "running" }
  | { state: "requires_action"; request: AgentInteractionKindDto }
  | { state: "idle"; stopReason: AgentStopReasonDto | null }
  | { state: "unknown" }
) & {
  source: "svode_runtime" | "managed_pty" | "native_status_reader" | "none";
  confidence: "exact" | "approximate";
};

export interface AgentTurnStateDto {
  /** The current turn, or the last one once it ended. */
  turnId: string | null;
  phase: "none" | "running" | "cancelling";
  lastOutcome: AgentStopReasonDto | null;
  status: AgentSessionStatusDto;
}

export interface AgentHistoryStateDto {
  source: "live" | "replay" | "none";
  available: boolean;
  /** Number of evicted items when the retained history is truncated. */
  truncatedItems: number | null;
  /** Number of whole turns among them; items outside a turn do not count. */
  truncatedTurns: number | null;
}

export type AgentToolKindDto =
  | "read"
  | "edit"
  | "delete"
  | "move"
  | "search"
  | "execute"
  | "think"
  | "fetch"
  | "switch_mode"
  | "other";

/** A file a tool call works with, by its absolute path. */
export interface AgentToolLocationDto {
  path: string;
  sourceRef?: string;
  sourceName?: string;
  /** How the call changes the file, when that is known. */
  change: "created" | "modified" | "deleted" | "moved" | null;
  /** Lines the call's diffs of the file add and remove; null without a diff. */
  lines: { added: number; removed: number } | null;
}

/** One MCP call a tool call is, recognized by the form of its agent. */
export interface AgentMcpCallDto {
  server: string;
  tool: string;
  /** A call of the Svode MCP server whose tool changes the project. */
  changesProject: boolean;
}

export interface AgentPlanEntryDto {
  content: string;
  priority: "high" | "medium" | "low";
  status: "pending" | "in_progress" | "completed";
}

/** One part of a user message in the order it was written. */
export type AgentMessageSegmentDto =
  | { type: "text"; text: string }
  /** A link to a file; `uri` is a `file://` URI for local files. */
  | { type: "link"; uri: string; name: string }
  | { type: "image"; uri: string | null; name: string | null };

export type AgentMediaKindDto = "image" | "video" | "audio" | "file";

/**
 * A file or media of an agent message or a tool call. Its data is never in
 * the snapshot: a segment with `hasData` is read by item and segment id.
 */
export interface AgentMediaSegmentDto {
  /** Unique within the item. */
  id: string;
  /** From the agent's MIME type, else from the file extension. */
  kind: AgentMediaKindDto;
  name: string | null;
  mimeType: string | null;
  /** Absolute path of the local file. */
  path: string | null;
  sourceRef?: string;
  sourceName?: string;
  /** Size in bytes the agent reported, or that of the data. */
  size: number | null;
  /** The runtime holds the data the agent sent without a file. */
  hasData: boolean;
  /** In an agent message, the place in its text in UTF-16 code units. */
  offset: number | null;
}

/** A prompt part: text, or a link to a file by its absolute path. */
export type AgentPromptPartDto =
  | { type: "text"; text: string }
  | { type: "file"; path: string; name: string };

export type AgentActivityItemDto =
  /**
   * The summary is the text; `segments` is the whole message in order once
   * it links a file or an image, empty for a text-only message.
   * For either role, messageTimestampMs is the agent-reported Unix time, when known.
   */
  (
    | { kind: "user_message"; segments: AgentMessageSegmentDto[]; messageTimestampMs?: number; forkAvailable?: boolean }
    /** `media` stand at their places in the text, in order. */
    | { kind: "agent_message"; media: AgentMediaSegmentDto[]; messageTimestampMs?: number; forkAvailable?: boolean }
    | {
        kind: "directed";
        sender: string | null;
        recipient: string | null;
        senderMessage: string | null;
        recipientMessage: string | null;
        media: AgentMediaSegmentDto[];
      }
    | { kind: "reasoning" }
    /** `media` holds what the call produced or showed, in order. */
    | {
        kind: "tool_call";
        sessions?: string[];
        tool: AgentToolKindDto;
        media: AgentMediaSegmentDto[];
        /** Without repeats, in order of first appearance. */
        locations: AgentToolLocationDto[];
        mcpCalls: AgentMcpCallDto[];
      }
    | { kind: "mode_change" }
    | { kind: "config_change" }
    /** The turn's plan; a later plan of the turn replaces it in place. */
    | { kind: "plan"; entries: AgentPlanEntryDto[] }
    /** A resolved request; a permission belongs to its tool call row. */
    | {
        kind: "interaction";
        request: AgentInteractionKindDto;
        state: AgentInteractionStateDto;
        toolCallId: string | null;
        option: string | null;
        declined: boolean;
      }
    | {
        kind: "turn_outcome";
        reason: AgentStopReasonDto;
        durationMs: number | null;
      }
    | { kind: "error" }
    /** A warning the agent reported; it does not fail the turn. */
    | { kind: "warning" }
    | { kind: "interrupted"; durationMs: number | null }
    | { kind: "generic"; label: string }
  ) & {
    id: string;
    turnId: string | null;
    status: "pending" | "in_progress" | "completed" | "failed" | null;
    /** Bounded compact text; the full content is the detail. */
    summary: string;
    hasDetail: boolean;
  };

export type AgentInteractionStateDto =
  | "pending"
  | "answered"
  | "cancelled"
  | "expired";

export interface AgentChoiceOptionDto {
  id: string;
  label: string;
  description: string | null;
}

export type AgentFieldInputDto =
  | {
      type: "text";
      default: string | null;
      minLength: number | null;
      maxLength: number | null;
      format: string | null;
      pattern: string | null;
    }
  | {
      type: "number";
      default: number | null;
      minimum: number | null;
      maximum: number | null;
    }
  | {
      type: "integer";
      default: number | null;
      minimum: number | null;
      maximum: number | null;
    }
  | { type: "boolean"; default: boolean | null }
  | {
      type: "single_choice";
      options: AgentChoiceOptionDto[];
      default: string | null;
    }
  | {
      type: "multiple_choice";
      options: AgentChoiceOptionDto[];
      default: string[];
      minItems: number | null;
      maxItems: number | null;
    };

export interface AgentQuestionFieldDto {
  id: string;
  title: string;
  description: string | null;
  required: boolean;
  input: AgentFieldInputDto;
}

export interface AgentPendingInteractionDto {
  child?: string;
  remaining?: number;
  /** Runtime-assigned, unique across session generations. */
  id: string;
  kind: AgentInteractionKindDto;
  title: string;
  /** The tool call a permission is for; its item carries the subject. */
  toolCallId: string | null;
  /** Permission options; empty for a question. */
  options: {
    id: string;
    label: string;
    kind:
      | "allow_once"
      | "allow_always"
      | "reject_once"
      | "reject_always"
      | "other";
  }[];
  /** Question fields in the agent's order; empty for a permission. */
  fields: AgentQuestionFieldDto[];
  state: AgentInteractionStateDto;
}

export type AgentSettingCategoryDto =
  | "mode"
  | "model"
  | "thought_level"
  | "other";

/** A session setting the agent declared, in its order. */
export interface AgentSessionSettingDto {
  id: string;
  name: string;
  description: string | null;
  category: AgentSettingCategoryDto;
  /** Confirmed by the agent. */
  currentValue: string;
  options: { value: string; name: string; description: string | null }[];
}

/** A slash command the agent declared; it goes to the agent as prompt text. */
export interface AgentSessionCommandDto {
  name: string;
  description: string;
  /** The agent's hint for the input after the command. */
  hint: string | null;
}

/** The agent's last report of its context window. */
export interface AgentSessionUsageDto {
  /** Tokens currently in the context. */
  used: number;
  /** Size of the context window. */
  size: number;
  /** Cumulative cost of the session; `currency` is an ISO 4217 code. */
  cost: { amount: number; currency: string } | null;
}

export interface AgentAssignmentDto {
  id: string;
  group: string;
  parent: string;
  child: string;
  number: number;
  parentTurn: string | null;
  afterItem: string | null;
  title: string | null;
  description: string | null;
  state: "unknown" | "running" | "requires_action" | { idle: AgentStopReasonDto | null };
  current: boolean;
  canCancel: boolean;
  waiting: boolean;
  cancellation: "requested" | "unconfirmed" | null;
  startedMs: number | null;
  endedMs: number | null;
  actions: number;
  lastAction: string | null;
  preview: string | null;
}

export interface AgentSessionSnapshotDto {
  assignments?: AgentAssignmentDto[];
  forkEpoch?: string;
  seq: number;
  session: AgentSessionKeyDto;
  connection: AgentConnectionStateDto;
  turn: AgentTurnStateDto;
  items: AgentActivityItemDto[];
  pending: AgentPendingInteractionDto | null;
  history: AgentHistoryStateDto;
  writer: AgentWriterStateDto;
  settings: AgentSessionSettingDto[];
  /** The slash commands the agent offers now. */
  commands: AgentSessionCommandDto[];
  usage: AgentSessionUsageDto | null;
  /** The session title the agent reported. */
  title: string | null;
  /** Absent on older hosts and when the agent has no current suggestion. */
  promptSuggestion?: string | null;
}

/** Exactly one change with seq = previous + 1. */
export type AgentSessionDeltaDto = { seq: number } & (
  | { change: "item"; value: AgentActivityItemDto }
  | { change: "assignment"; value: AgentAssignmentDto }
  | { change: "forget_assignment"; value: string }
  | { change: "turn"; value: AgentTurnStateDto }
  /** A non-`pending` state clears the pending interaction. */
  | { change: "pending"; value: AgentPendingInteractionDto }
  | { change: "history"; value: AgentHistoryStateDto }
  /** Retention evicted these items; the history carries the marker. */
  | {
      change: "truncated";
      value: { itemIds: string[]; history: AgentHistoryStateDto };
    }
  | { change: "connection"; value: AgentConnectionStateDto }
  | { change: "writer"; value: AgentWriterStateDto }
  /** Replaces the whole set of session settings. */
  | { change: "settings"; value: AgentSessionSettingDto[] }
  /** Replaces the whole set of slash commands. */
  | { change: "commands"; value: AgentSessionCommandDto[] }
  | { change: "usage"; value: AgentSessionUsageDto }
  | { change: "title"; value: string }
  | { change: "prompt_suggestion"; value: string | null }
);

/** The snapshot first, then the deltas after it in seq order. */
export type AgentActivityMessageDto =
  | { type: "snapshot"; value: AgentSessionSnapshotDto }
  | { type: "delta"; value: AgentSessionDeltaDto }
  /** The Desktop relay could not restore delivery. Not an agent status change. */
  | { type: "unavailable" };

export type AgentDetailBlockDto =
  | { type: "text"; text: string }
  /** Text beyond the per-item bound: its head and tail with the number of characters omitted between them. */
  | { type: "excerpt"; head: string; omittedChars: number; tail: string }
  | { type: "diff"; path: string; oldText: string | null; newText: string }
  /** An agent-side terminal; display only. */
  | { type: "terminal"; terminalId: string };

export type AgentDetailOutcomeDto =
  | { outcome: "available"; blocks: AgentDetailBlockDto[] }
  | {
      outcome: "unavailable";
      reason: "too_large" | "not_provided" | "released";
    }
  | { outcome: "error"; message: string };

export type AgentMediaOutcomeDto =
  /** `data` is base64. */
  | { outcome: "available"; mimeType: string; data: string }
  | {
      outcome: "unavailable";
      reason: "too_large" | "not_provided" | "released";
    }
  | { outcome: "error"; message: string };

export type AgentInteractionAnswerDto =
  | { type: "option"; optionId: string }
  | {
      type: "form";
      values: Record<string, boolean | number | string | string[]>;
    }
  | { type: "decline" };

export type AgentAnswerOutcomeDto =
  | { outcome: "accepted" }
  /** Nothing was sent; `state` is null for an unknown interaction. */
  | { outcome: "not_pending"; state: AgentInteractionStateDto | null };

/** Code of a typed runtime refusal, e.g. `turn_active` or `invalid_answer`. */
export type AgentRuntimeErrorCode =
  | "spawn"
  | "initialize"
  | "connection_not_found"
  | "connection_closed"
  | "session_not_found"
  | "connection_taken"
  | "open_unsupported"
  | "qwen_legacy_drive_root"
  | "read_only_unsupported"
  | "fork_history_mismatch"
  | "writer_required"
  | "list_unsupported"
  | "file_unavailable"
  | "git_version_author_conflict"
  | "turn_active"
  | "invalid_answer"
  | "auth_required"
  | "writer_refused"
  | "setting_refused"
  | "draft_unsupported"
  | "timeout"
  | "agent"
  | "protocol";

export function agentRuntimeErrorCode(
  error: unknown,
): AgentRuntimeErrorCode | null {
  if (isGitVersionAuthorConflict(error)) return "git_version_author_conflict";
  if (
    error &&
    typeof error === "object" &&
    "kind" in error &&
    error.kind === "agent_runtime" &&
    "code" in error &&
    typeof error.code === "string"
  ) {
    return error.code as AgentRuntimeErrorCode;
  }
  return null;
}

/** Why a setting value did not apply (`setting_refused`). */
export interface AgentSettingRefusalDto {
  setting: string;
  value: string;
  reason:
    | { kind: "not_declared" }
    /** The draft session takes values only with its first prompt. */
    | { kind: "before_first_prompt" }
    | { kind: "agent"; message: string };
}

export function agentSettingRefusal(
  error: unknown,
): AgentSettingRefusalDto | null {
  if (agentRuntimeErrorCode(error) !== "setting_refused") return null;
  const refusal = error as Partial<AgentSettingRefusalDto>;
  if (
    typeof refusal.setting !== "string" ||
    typeof refusal.value !== "string" ||
    !refusal.reason
  ) {
    return null;
  }
  return {
    setting: refusal.setting,
    value: refusal.value,
    reason: refusal.reason,
  };
}

export interface AgentInfoDto {
  name: string | null;
  version: string | null;
  capabilities: {
    loadSession: boolean;
    listSessions: boolean;
    resumeSession: boolean;
    closeSession: boolean;
  };
}

/** Why an agent cannot start now; each is its own recoverable outcome. */
export type AgentLaunchUnavailableDto =
  | { code: "disabled" }
  | { code: "executable_missing"; executable: string }
  | { code: "not_supported" }
  | { code: "node_missing"; required: number }
  | { code: "node_unsupported"; version: string; required: number }
  | { code: "node_unknown"; message: string }
  | { code: "adapter_not_installed" }
  | { code: "adapter_needs_update"; installedVersion: string }
  | { code: "cli_unsupported"; agent?: string; version: string; minimum: string };

export type AgentCheckDto =
  | { state: "ready"; agent: AgentInfoDto }
  | { state: "unavailable"; reason: AgentLaunchUnavailableDto }
  | { state: "auth_required"; message: string }
  | { state: "failed_to_start"; message: string };

export function wireSessionKey(session: AgentSessionKeyDto): AgentSessionKeyDto {
  const {agent, namespace, sessionId} = session;
  return {agent, namespace, sessionId};
}

function routedAgentCall<T>(operation: string, params: Record<string, unknown>, lease?: string): Promise<T> {
  const session = params.session as AgentSessionKeyDto | undefined;
  const route = lease ?? session?.lease;
  const wire = session ? {...params,session:wireSessionKey(session)} : params;
  return route ? invokeLinkedSession<T>(route, operation, wire) : invokeRuntime<T>(operation, wire);
}

function sessionLease<T extends {session?: AgentSessionKeyDto | null}>(result: T, lease?: string, projectPath?: string): T {
  if (!lease || !result.session) return result;
  return {...result,session:{...result.session,lease,projectPath}};
}

/**
 * The user's explicit check of an agent: starts it, runs `initialize` and
 * closes it unless something else needs the connection.
 */
export function checkAgent(agent: string, lease?: string): Promise<AgentCheckDto> {
  return routedAgentCall<AgentCheckDto>("agent_runtime_check", { agent }, lease);
}

/** Opens a delivery of the session's activity; resolves to its id. */
export function subscribeAgentSession(
  session: AgentSessionKeyDto,
  onMessage: (message: AgentActivityMessageDto) => void,
  // An opt-in consumer names null for the root or the exact assignment for a child.
  assignment?: string | null,
): Promise<number> {
  const target = {
    session: wireSessionKey(session),
    ...(assignment !== undefined && { delegation: true, assignment: assignment ?? undefined }),
  };
  return session.lease
    ? openLinkedSessionStream<number, AgentActivityMessageDto>(session.lease, "agent_runtime_subscribe", target, onMessage)
    : openRuntimeStream<number, AgentActivityMessageDto>("agent_runtime_subscribe", target, onMessage);
}

export function unsubscribeAgentSession(subscription: number, lease?: string): Promise<void> {
  return routedAgentCall<void>("agent_runtime_unsubscribe", { subscription }, lease);
}

export function readAgentActivityDetail(
  session: AgentSessionKeyDto,
  itemId: string,
  assignment = session.assignment,
): Promise<AgentDetailOutcomeDto> {
  if (assignment !== undefined) {
    return routedAgentCall<AgentDetailOutcomeDto>("agent_runtime_child_detail", { session, assignment, itemId });
  }
  return routedAgentCall<AgentDetailOutcomeDto>("agent_runtime_detail", {
    session,
    itemId,
  });
}

/** The data of a media segment the runtime holds for an item. */
export function readAgentMedia(
  session: AgentSessionKeyDto,
  itemId: string,
  segmentId: string,
  assignment = session.assignment,
): Promise<AgentMediaOutcomeDto> {
  if (assignment !== undefined) {
    return routedAgentCall<AgentMediaOutcomeDto>("agent_runtime_child_media", { session, assignment, itemId, segmentId });
  }
  return routedAgentCall<AgentMediaOutcomeDto>("agent_runtime_media", {
    session,
    itemId,
    segmentId,
  });
}

/**
 * What a prompt asks beyond its text (Stage 11 1.E «Ходы агентов», п. 5):
 * `agent_commits` — the user asked the agent to commit, so Svode does not
 * wrap the turn in a version.
 */
export type AgentTurnMarkDto = "agent_commits";

/** Resolves to the turn id once the runtime accepted the prompt. */
export function promptAgentSession(
  session: AgentSessionKeyDto,
  prompt: AgentPromptPartDto[],
  mark?: AgentTurnMarkDto | null,
): Promise<string> {
  return routedAgentCall<string>(
    "agent_runtime_prompt",
    mark ? { session, prompt, mark } : { session, prompt },
  );
}

export type AgentForkOutcomeDto =
  | { outcome: "opened"; sessionId: string; session: AgentSessionKeyDto }
  | { outcome: "load_failed"; sessionId: string }
  | { outcome: "history_mismatch"; sessionId: string }
  | { outcome: "refused" }
  | { outcome: "unknown" };

/** A failed load is retried by opening its sessionId, never by repeating this mutation. */
export async function forkAgentSession(
  projectPath: string,
  session: AgentSessionKeyDto,
  itemId: string,
  seq: number,
  forkEpoch: string,
): Promise<AgentForkOutcomeDto> {
  try {
    const result = await routedAgentCall<AgentForkOutcomeDto>("agent_runtime_fork_session", {
      projectPath,
      session,
      itemId,
      seq,
      forkEpoch,
    });
    return result.outcome === "opened" ? sessionLease(result, session.lease, projectPath) : result;
  } catch (error) {
    if (error instanceof RuntimeCreationNeedsCheck || error instanceof RuntimeOutcomeUnknownError) {
      return { outcome: "unknown" };
    }
    throw error;
  }
}

export function cancelAgentChild(
  session: AgentSessionKeyDto,
  { child, id }: Pick<AgentAssignmentDto, "child" | "id">,
): Promise<boolean> {
  return routedAgentCall<boolean>("agent_runtime_child_cancel", { session, child, assignment: id });
}

export function cancelAgentTurn(session: AgentSessionKeyDto): Promise<void> {
  return routedAgentCall<void>("agent_runtime_cancel", { session });
}

export function answerAgentInteraction(
  session: AgentSessionKeyDto,
  interaction: string,
  answer: AgentInteractionAnswerDto,
): Promise<AgentAnswerOutcomeDto> {
  return routedAgentCall<AgentAnswerOutcomeDto>("agent_runtime_answer", {
    session,
    interaction,
    answer,
  });
}

/** What Svode knows about a process outside it writing to the session. */
export type AgentExternalLivenessDto = "free" | "external_active" | "unknown";

/** What opening an existing session in the chat did. */
export type AgentSessionOpeningDto =
  /** The snapshot's writer tells whether the runtime drives or only read it. */
  | {
      outcome: "opened";
      session: AgentSessionKeyDto;
      liveness: AgentExternalLivenessDto;
      /** A session read without a writer: what its own last turn gives attaching it. */
      sessionValues?: AgentSessionValuesDto;
    }
  /**
   * Attaching needs the user's confirmation of this attempt; `turnOpen`:
   * the agent's native status tells a turn open, which attaching may
   * interrupt if another process still runs it.
   */
  | { outcome: "confirmation_required"; turnOpen: boolean }
  | { outcome: "external_active" }
  /** A managed terminal of Svode drives the session. */
  | { outcome: "terminal_active" }
  | { outcome: "unsupported" }
  | { outcome: "unavailable"; reason: AgentLaunchUnavailableDto }
  | { outcome: "auth_required"; message: string };

/**
 * What opening a session in the chat is for: reading its history, attaching
 * it for its first send, which needs a confirmation only while a turn is
 * open, or attaching it as the user confirmed this one attempt.
 */
export type AgentSessionOpenIntentDto = "read" | "send" | "confirmed";

/**
 * Opens a listed session in the chat without sending a prompt for
 * `intent`; `settings` are the values it is attached with before any
 * prompt; a value the session refuses fails the opening
 * (`setting_refused`).
 */
export function openAgentSession(
  projectPath: string,
  sessionId: string,
  intent: AgentSessionOpenIntentDto,
  settings: AgentSettingValueDto[],
  lease?: string,
): Promise<AgentSessionOpeningDto> {
  return routedAgentCall<AgentSessionOpeningDto>("agent_runtime_open_session", {
    projectPath,
    sessionId,
    intent,
    settings,
  }, lease).then(outcome => outcome.outcome === "opened" ? sessionLease(outcome,lease,projectPath) : outcome);
}

/** The chat stops driving the session between turns. */
export function releaseAgentSession(
  session: AgentSessionKeyDto,
): Promise<void> {
  return routedAgentCall<void>("agent_runtime_release_session", { session });
}

/** A value for one declared session setting. */
export interface AgentSettingValueDto {
  setting: string;
  value: string;
}

/**
 * The declared values that match the model and reasoning of a session's
 * last turn in its agent's native store (DF-171 R2), the model first.
 */
export interface AgentSessionValuesDto {
  values: AgentSettingValueDto[];
  /** The session's model when no declared model matches it. */
  unavailableModel: string | null;
}

/**
 * Changes a declared setting of the session; resolves once the agent
 * confirmed the value, which also arrives as a settings delta. A refusal
 * (`setting_refused`) keeps the value.
 */
export function setAgentSessionSetting(
  session: AgentSessionKeyDto,
  value: AgentSettingValueDto,
): Promise<void> {
  return routedAgentCall<void>("agent_runtime_set_setting", { session, value });
}

/** What a new session draft shows for its agent. */
export interface DraftAgentDto {
  /** Present while the ready agent's connection is held for the draft. */
  hold: number | null;
  check: AgentCheckDto;
  /**
   * The session the draft created without a prompt, where the agent's
   * recorded evidence allows it: its settings and commands show in the
   * draft, and the first send of a new session goes to it.
   */
  session: AgentSessionKeyDto | null;
  /**
   * The draft session keeps its values until the first prompt: values
   * chosen before it apply with the first send.
   */
  keepsValuesUntilSend: boolean;
}

/**
 * A new session draft chose `agent` in the Space `cwd`: its connection
 * starts so the draft shows its readiness before the first prompt.
 */
export function holdDraftAgent(
  agent: string,
  cwd: string,
  lease?: string, projectPath?: string,
): Promise<DraftAgentDto> {
  return routedAgentCall<DraftAgentDto>("agent_runtime_hold_draft", { agent, cwd }, lease).then(result => sessionLease(result,lease,projectPath));
}

export function releaseDraftAgent(hold: number, lease?: string): Promise<void> {
  return routedAgentCall<void>("agent_runtime_release_draft", { hold }, lease);
}

/**
 * The settings an agent declared in one of its sessions on this device for
 * one model, with when and by which version of the agent (Stage 11 `03`).
 */
export interface AgentDeclarationDto {
  agent: string;
  /** The model value they were declared with; null without a model. */
  model: string | null;
  settings: AgentSessionSettingDto[];
  /** Milliseconds since the Unix epoch. */
  declaredAt: number;
  agentVersion: string | null;
}

/** What `agent` declared last on this device, per model, the latest first. */
export function lastAgentDeclarations(
  agent: string, lease?: string,
): Promise<AgentDeclarationDto[]> {
  return routedAgentCall<AgentDeclarationDto[]>("agent_runtime_last_declarations", {
    agent,
  },lease);
}

export type StartedAgentSessionDto =
  | {
      outcome: "started";
      session: AgentSessionKeyDto;
      /** The catalogue id the session is listed under. */
      sessionId: string;
      turnId: string;
    }
  | { outcome: "unavailable"; reason: AgentLaunchUnavailableDto };

/**
 * The first send of a new session draft: the session the draft `hold`
 * created takes the prompt; otherwise a new session in `cwd` is created
 * with `settings` first.
 */
export function startAgentSession(request: {
  agent: string;
  cwd: string;
  settings: AgentSettingValueDto[];
  prompt: AgentPromptPartDto[];
  hold: number | null;
  mark?: AgentTurnMarkDto | null;
}, lease?: string, projectPath?: string): Promise<StartedAgentSessionDto> {
  const { mark, ...rest } = request;
  return routedAgentCall<StartedAgentSessionDto>(
    "agent_runtime_start_session",
    mark ? { ...rest, mark } : rest, lease,
  ).then(outcome => outcome.outcome === "started" ? sessionLease(outcome,lease,projectPath) : outcome);
}
