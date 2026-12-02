import * as m from "@/paraglide/messages.js";
import type { ProjectConnectionPhase } from "@/platform/runtime/connection";

const labels: Record<ProjectConnectionPhase, () => string> = {
  connecting: m.runtime_connection_connecting,
  connected: m.runtime_connection_connected,
  reconnecting: m.runtime_connection_reconnecting,
  restarted: m.runtime_connection_restarted,
  rejected: m.runtime_connection_rejected,
  needsLogin: m.runtime_connection_needs_login,
  hostUnavailable: m.runtime_connection_host_unavailable,
  runtimeStopped: m.runtime_connection_runtime_stopped,
  stopping: m.runtime_connection_stopping,
  disconnected: m.runtime_connection_disconnected,
  machineRemoved: m.runtime_connection_machine_removed,
  machineChanged: m.runtime_connection_machine_changed,
  projectUnavailable: m.runtime_connection_missing_capability,
  missingCapability: m.runtime_connection_missing_capability,
  updateHost: m.runtime_connection_incompatible,
  updateClient: m.runtime_connection_incompatible,
};

const reasons: Partial<Record<ProjectConnectionPhase, () => string>> = {
  reconnecting: m.runtime_connection_reconnect_reason,
  rejected: m.runtime_connection_reject_reason,
  needsLogin: m.runtime_connection_login_reason,
  hostUnavailable: m.runtime_connection_host_reason,
  runtimeStopped: m.runtime_connection_stopped_reason,
  stopping: m.runtime_connection_stopping_reason,
  disconnected: m.runtime_connection_disconnected_reason,
  machineRemoved: m.runtime_connection_machine_removed_reason,
  machineChanged: m.runtime_connection_machine_reason,
  projectUnavailable: m.runtime_connection_project_reason,
  missingCapability: m.project_open_runtime_missing_capabilities,
  updateHost: m.runtime_connection_update_host,
  updateClient: m.runtime_connection_update_client,
};

export function connectionLabel(phase: ProjectConnectionPhase) {
  return labels[phase]();
}
export function connectionReason(phase: ProjectConnectionPhase) {
  return reasons[phase]?.();
}
