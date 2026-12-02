import { RuntimeCreationUnconfirmed } from "@/features/runtime-connection/recovery";
import {
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
  RuntimeOutcomeUnknownError,
} from "@/platform/runtime/client";
import { toast } from "sonner";
import {
  pageNameConflictFromError,
  takenNameMessage,
  treeOrderUnreadableToast,
} from "@/features/page/page-api";
import * as m from "@/paraglide/messages.js";

function runtimeActionError(error: unknown): error is Error {
  return (
    error instanceof RemoteRuntimeActionError ||
    error instanceof RuntimeCapabilityUnavailableError ||
    error instanceof RuntimeOutcomeUnknownError
  );
}

export function handleError(error: unknown) {
  if (error instanceof RuntimeCreationUnconfirmed) return;
  console.error(error);
  toast.error(runtimeActionError(error) ? error.message : m.toast_error());
}

export function handleItemCreateError(
  error: unknown,
  spaceName: string | null,
) {
  if (error instanceof RuntimeCreationUnconfirmed) return;
  if (runtimeActionError(error)) {
    toast.error(error.message);
    return;
  }
  console.error(error);
  const conflict = pageNameConflictFromError(error);
  const conflictPath = conflict?.conflicts[0]?.path;
  toast.error(
    conflictPath
      ? m.page_name_conflict({ path: conflictPath })
      : (takenNameMessage(error, spaceName) ?? m.board_create_error()),
  );
}

/** Shows the unreadable page order toast; false for any other error. */
export function notifyTreeOrderUnreadable(error: unknown) {
  const orderToast = treeOrderUnreadableToast(error);
  if (!orderToast) return false;
  toast.error(orderToast.title, { description: orderToast.description });
  return true;
}

export function handleItemMoveError(error: unknown, spaceName: string | null) {
  if (notifyTreeOrderUnreadable(error)) return;
  toast.error(
    runtimeActionError(error)
      ? error.message
      : (takenNameMessage(error, spaceName) ?? m.board_move_error()),
  );
}
