import { invokeCommand, NativeChannel } from "@/platform/native/invoke";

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
    if (
      error &&
      typeof error === "object" &&
      "class" in error &&
      error.class === "operation" &&
      "evidence" in error
    ) {
      throw error.evidence;
    }
    throw error;
  }
}
