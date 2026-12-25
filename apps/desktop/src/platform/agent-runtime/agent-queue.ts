import {
  invokeLinkedSession,
  invokeRuntime,
  openLinkedSessionStream,
  openRuntimeStream,
} from "@/platform/runtime/client";
import {
  wireSessionKey,
  unsubscribeAgentSession,
  type AgentSessionKeyDto,
  type AgentPromptPartDto,
  type AgentTurnMarkDto,
  type AgentStopReasonDto,
} from "./agent-runtime-api";

export interface QueueMessage {
  parts: (
    | AgentPromptPartDto
    | { type: "device"; slot: number; name: string }
  )[];
  mark?: AgentTurnMarkDto | null;
  attempt?: string | null;
}
export interface QueueRow {
  id: string;
  version: number;
  message: QueueMessage;
  editing: boolean;
  sending: boolean;
  uncertain: boolean;
}
export type QueueReason =
  | {
      kind:
        | "stopped"
        | "editor_lost"
        | "writer_lost"
        | "access_lost"
        | "send_failed"
        | "unconfirmed"
        | "stale"
        | "unsupported"
        | "prompt_required"
        | "refused"
        | "cancel_timeout";
    }
  | { kind: "turn"; reason: AgentStopReasonDto };
export interface QueueSnapshot {
  revision: number;
  paused: QueueReason | null;
  rows: QueueRow[];
  sendingOperation: string | null;
  steerTurn?: string;
}
export interface QueueReply {
  applied: boolean;
  snapshot: QueueSnapshot;
  reason?: QueueReason;
  turnId?: string;
}
type RowRef = { row: string; version: number };
export type QueueAction =
  | { kind: "enqueue"; message: QueueMessage }
  | {
      kind: "send";
      mode: "steer" | "replace" | "prompt";
      source:
        | ({ kind: "row"; confirmDuplicate: boolean } & RowRef)
        | { kind: "draft"; message: QueueMessage };
    }
  | ({ kind: "save"; message: QueueMessage } & RowRef)
  | ({ kind: "edit" | "cancel_edit" | "remove" } & RowRef)
  | { kind: "stop" }
  | { kind: "resume"; revision: number };

export function agentQueue(session: AgentSessionKeyDto, projectPath: string) {
  const params = { session: wireSessionKey(session), projectPath };
  const read = "agent_runtime_queue_snapshot";
  const lease = session.lease;
  return {
    snapshot: () =>
      lease
        ? invokeLinkedSession<QueueSnapshot>(lease, read, params)
        : invokeRuntime<QueueSnapshot>(read, params),
    watch: (changed: (message: { type: "changed" | "unavailable" }) => void) =>
      lease
        ? openLinkedSessionStream<number, { type: "changed" | "unavailable" }>(
            lease,
            read,
            params,
            changed,
          )
        : openRuntimeStream<number, { type: "changed" | "unavailable" }>(
            read,
            params,
            changed,
          ),
    close: (id: number) => unsubscribeAgentSession(id, lease),
    change: (
      operation: string,
      expectedTurn: string | null,
      action: QueueAction,
    ) => {
      const args = { ...params, request: { operation, expectedTurn, action } };
      return lease
        ? invokeLinkedSession<QueueReply>(lease, "agent_runtime_queue", args)
        : invokeRuntime<QueueReply>("agent_runtime_queue", args);
    },
  };
}
