import type { AgentAssignmentDto as Assignment } from "../api/chat";
import * as m from "@/paraglide/messages.js";

export function childName(row: Assignment) {
  return (
    row.title?.trim() ||
    row.description?.trim().split("\n")[0] ||
    m.sessions_child_name({ number: row.number })
  );
}

export function waiting(row: Assignment) {
  return row.waiting || row.state === "requires_action";
}

export function outcome(row: Assignment) {
  return typeof row.state === "object" ? row.state.idle : undefined;
}

export function childStatus(row: Assignment) {
  if (row.cancellation === "unconfirmed") return m.sessions_child_uncertain();
  if (row.cancellation === "requested") return m.sessions_chat_stopping();
  if (waiting(row)) return m.sessions_status_requires_action();
  if (row.state === "running") return m.sessions_status_running();
  switch (outcome(row)) {
    case "end_turn":
      return m.sessions_status_done();
    case "error":
      return m.sessions_status_error();
    case "cancelled":
      return m.sessions_status_cancelled();
    case "interrupted":
      return m.sessions_status_interrupted();
    case "max_tokens":
      return m.sessions_status_reason_max_tokens();
    case "max_turn_requests":
      return m.sessions_status_reason_max_turn_requests();
    case "refusal":
      return m.sessions_status_reason_refusal();
    case null:
      return m.sessions_child_idle();
    default:
      return m.sessions_status_unknown();
  }
}

export function active(row: Assignment) {
  return row.current && (row.state === "running" || waiting(row));
}

export function groupAssignments(rows: readonly Assignment[]) {
  const groups = new Map<string, Assignment[]>();
  for (const row of rows) {
    const list = groups.get(row.group);
    if (list) list.push(row);
    else groups.set(row.group, [row]);
  }
  return groups;
}
