import { invokeCommand } from "@/platform/native/invoke";

/** The native window selects the output location. No OS or host path is accepted. */
export function saveContentCopy(input: {
  capabilityToken: string;
  filename: string;
  attemptId: string;
  locale: string;
}): Promise<"saved" | "cancelled"> {
  return invokeCommand("save_content_copy", input);
}

export function cancelContentCopy(attemptId: string): Promise<void> {
  return invokeCommand("cancel_content_copy", { attemptId });
}
