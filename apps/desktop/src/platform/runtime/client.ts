import { invokeCommand } from "@/platform/native/invoke";

export async function invokeRuntime<T>(
  operation: string,
  params: Record<string, unknown> = {},
  connectionId?: number,
): Promise<T> {
  try {
    return await invokeCommand<T>("runtime_request", {
      request: { type: "call", operation, params },
      connectionId,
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
