import * as m from "@/paraglide/messages.js";

export function exportError(error: unknown): string {
  if (typeof error !== "object" || error === null)
    return m.file_export_failed();
  if ("class" in error) {
    switch (error.class) {
      case "capability_unavailable":
      case "remote_capability_unavailable":
      case "incompatible_runtime":
        return m.file_export_capability_unavailable();
      case "runtime_unavailable":
      case "runtime_restarted":
      case "remote_connection_unavailable":
      case "address_denied":
        return m.file_export_source_changed();
    }
  }
  if (
    "evidence" in error &&
    typeof error.evidence === "object" &&
    error.evidence !== null &&
    "kind" in error.evidence
  ) {
    switch (error.evidence.kind) {
      case "destination_changed":
        return m.file_export_destination_changed();
      case "destination_unavailable":
        return m.file_export_destination_unavailable();
      case "source_missing":
        return m.file_export_source_missing();
      case "source_changed":
        return m.file_export_source_changed();
    }
  }
  return m.file_export_failed();
}
