import * as m from "@/paraglide/messages.js";

export function getRootProjectErrorDescription(
  err: unknown,
): string | undefined {
  if (err && typeof err === "object" && "kind" in err) {
    if (err.kind === "project_folder_uninitialized")
      return m.home_project_folder_uninitialized();
    if (err.kind === "project_routine_history_missing")
      return m.home_project_routine_history_missing();
  }

  const message =
    typeof err === "string"
      ? err
      : err instanceof Error
        ? err.message
        : err && typeof err === "object" && "message" in err
          ? String((err as { message: unknown }).message)
          : "";

  return message.trim() || undefined;
}
