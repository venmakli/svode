import type {
  AgentActivityMessageDto,
  AgentSessionDeltaDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";

/** Retained history may remain visible during recovery, but grants and suggestions are stale. */
export function withoutTransientActivity(snapshot: AgentSessionSnapshotDto) {
  if (snapshot.pending || snapshot.assignments?.some((row) => row.current || row.waiting || row.canCancel)) {
    snapshot = {
      ...snapshot,
      pending: null,
      assignments: snapshot.assignments?.map((row) => ({
        ...row,
        state: typeof row.state === "string" ? "unknown" : row.state,
        current: false,
        canCancel: false,
        waiting: false,
        cancellation: row.cancellation ? "unconfirmed" : null,
      })),
    };
  }
  if (!snapshot.items.some((item) => "forkAvailable" in item && item.forkAvailable)) {
    return snapshot.promptSuggestion ? { ...snapshot, promptSuggestion: null } : snapshot;
  }
  return {
    ...snapshot,
    promptSuggestion: null,
    items: snapshot.items.map((item) =>
      "forkAvailable" in item && item.forkAvailable ? { ...item, forkAvailable: false } : item,
    ),
  };
}

/** What one delivered message does to the local session activity. */
export type AgentActivityStep =
  | { kind: "state"; state: AgentSessionSnapshotDto }
  /** A duplicate of an applied delta. */
  | { kind: "unchanged" }
  /** A seq gap: drop the local state and subscribe again. */
  | { kind: "resubscribe" };

/**
 * Applies a delivered message to the local activity. A snapshot replaces the
 * state; a delta applies only with seq = current + 1.
 */
export function applyAgentActivityMessage(
  current: AgentSessionSnapshotDto | null,
  message: Exclude<AgentActivityMessageDto, { type: "unavailable" }>,
): AgentActivityStep {
  if (message.type === "snapshot") {
    return { kind: "state", state: message.value };
  }
  const delta = message.value;
  if (!current) return { kind: "resubscribe" };
  if (delta.seq <= current.seq) return { kind: "unchanged" };
  if (delta.seq !== current.seq + 1) return { kind: "resubscribe" };
  return { kind: "state", state: applyChange(current, delta) };
}

function applyChange(
  current: AgentSessionSnapshotDto,
  delta: AgentSessionDeltaDto,
): AgentSessionSnapshotDto {
  const next = { ...current, seq: delta.seq };
  switch (delta.change) {
    case "item": {
      const item = delta.value;
      const index = current.items.findIndex((known) => known.id === item.id);
      next.items =
        index === -1
          ? [...current.items, item]
          : current.items.map((known, at) => (at === index ? item : known));
      return next;
    }
    case "assignment": {
      const rows = current.assignments ?? [];
      const row = delta.value;
      const assignments = rows.some((known) => known.id === row.id)
        ? rows.map((known) => known.id === row.id ? row : known)
        : [...rows, row];
      return { ...next, assignments };
    }
    case "forget_assignment":
      return { ...next, assignments: current.assignments?.filter((row) => row.id !== delta.value) };
    case "turn":
      return { ...next, turn: delta.value };
    case "pending":
      return {
        ...next,
        pending: delta.value.state === "pending" ? delta.value : null,
      };
    case "history":
      return { ...next, history: delta.value };
    case "truncated": {
      const evicted = new Set(delta.value.itemIds);
      return {
        ...next,
        items: current.items.filter((item) => !evicted.has(item.id)),
        history: delta.value.history,
      };
    }
    case "connection":
      return { ...next, connection: delta.value };
    case "writer":
      return { ...next, writer: delta.value };
    case "settings":
      return { ...next, settings: delta.value };
    case "commands":
      return { ...next, commands: delta.value };
    case "usage":
      return { ...next, usage: delta.value };
    case "prompt_suggestion":
      return { ...next, promptSuggestion: delta.value };
    case "title":
      return { ...next, title: delta.value };
  }
}
