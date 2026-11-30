import * as m from "@/paraglide/messages.js";
import { invokeCommand, NativeChannel } from "@/platform/native/invoke";

export class RuntimeCapabilityUnavailableError extends Error {}

export function invokeRuntime<T>(
  operation: string,
  params: Record<string, unknown> = {},
  connectionId?: number,
): Promise<T> {
  return invokeRuntimeCall(operation, params, { connectionId });
}

/** Open an ordered stream from the runtime operation and return its result. */
export function openRuntimeStream<TResult, TMessage>(
  operation: string,
  params: Record<string, unknown>,
  onMessage: (message: TMessage) => void,
  connectionId?: number,
): Promise<TResult> {
  const channel = new NativeChannel<TMessage>(onMessage);
  return invokeRuntimeCall(operation, params, { channel, connectionId });
}

async function invokeRuntimeCall<T>(
  operation: string,
  params: Record<string, unknown>,
  transport: Record<string, unknown>,
): Promise<T> {
  try {
    return await invokeCommand<T>("runtime_request", {
      request: { type: "call", operation, params },
      ...transport,
    });
  } catch (error) {
    if (error && typeof error === "object" && "class" in error) {
      switch (error.class) {
        case "operation":
          if ("evidence" in error) throw error.evidence;
          break;
        case "runtime_unavailable":
          throw new Error(m.runtime_error_connection_unavailable(), { cause: error });
        case "runtime_restarted":
          throw new Error(m.runtime_error_restarted(), { cause: error });
        case "operation_outcome_unknown":
          throw new Error(m.runtime_error_outcome_unknown(), { cause: error });
        case "capability_unavailable":
          throw new RuntimeCapabilityUnavailableError(m.runtime_error_capability_unavailable(), { cause: error });
      }
    }
    throw error;
  }
}
