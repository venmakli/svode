import * as m from "@/paraglide/messages.js";
import type { ProjectConnectionPhase } from "@/platform/runtime/connection";

/** Waiting is not an unavailable runtime, and capability absence is known only
 * after a connected snapshot. */
export function sessionRuntimeMessage(runtime: {
  pending: boolean;
  phase: ProjectConnectionPhase | undefined;
  supported: boolean;
}) {
  if (runtime.pending) {
    return runtime.phase === "reconnecting"
      ? m.runtime_connection_reconnecting()
      : m.runtime_connection_connecting();
  }
  return runtime.supported
    ? m.runtime_error_connection_unavailable()
    : m.runtime_error_capability_unavailable();
}
