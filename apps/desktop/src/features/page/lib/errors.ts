import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { pageReadRefusal } from "@/platform/pages/read-error";
import { RemoteRuntimeActionError } from "@/platform/runtime/client";
import { takenNameMessage } from "./taken-name-error";
import { PageCreationUnconfirmed } from "./creation-outcome";

export function pageReadErrorMessage(error: unknown): string {
  switch (pageReadRefusal(error)) {
    case "denied":
      return m.page_detail_read_denied();
    case "busy":
      return m.page_detail_read_busy();
  }
  const message = error instanceof Error ? error.message : error;
  if (
    typeof message !== "string" ||
    !message.trim() ||
    message.includes("[object Object]")
  )
    return m.page_detail_read_retry();
  // Runtime errors with a cause already carry the localized explanation.
  return error instanceof Error && error.cause === undefined
    ? error.toString()
    : message;
}

export function handleError(error: unknown) {
  if (error instanceof PageCreationUnconfirmed) return;
  console.error(error);
  toast.error(
    error instanceof RemoteRuntimeActionError ? error.message : m.toast_error(),
  );
}

/**
 * A failed structural operation in a Space: a taken name names itself and
 * its folder, any other error shows the generic text.
 */
export function handleStructuralError(
  error: unknown,
  spaceName: string | null,
) {
  if (error instanceof PageCreationUnconfirmed) return;
  console.error(error);
  toast.error(
    error instanceof RemoteRuntimeActionError
      ? error.message
      : (takenNameMessage(error, spaceName) ?? m.toast_error()),
  );
}

export type PageHeaderSaveField =
  | "title"
  | "icon"
  | "description"
  | "cover"
  | "readme";

/** A failed write of a header field that leaves no draft to recover. */
export function showPageHeaderSaveError(
  field: PageHeaderSaveField,
  error: unknown,
) {
  if (error instanceof PageCreationUnconfirmed) return;
  console.error(error);
  toast.error(
    error instanceof RemoteRuntimeActionError
      ? error.message
      : pageHeaderSaveErrorMessage(field),
  );
}

function pageHeaderSaveErrorMessage(field: PageHeaderSaveField) {
  switch (field) {
    case "title":
      return m.page_save_error_title();
    case "icon":
      return m.page_save_error_icon();
    case "description":
      return m.page_save_error_description();
    case "cover":
      return m.page_save_error_cover();
    case "readme":
      return m.page_save_error_readme();
  }
}
