import { toast } from "sonner";
import {
  confirmRuntimeCreation,
  RuntimeCreationUnconfirmed,
} from "@/features/runtime-connection/recovery";
import * as m from "@/paraglide/messages.js";
import { attachmentImportRefusalMessage } from "./model/import-refusal";

export { attachmentImportRefusalMessage };
export { RuntimeCreationUnconfirmed as AttachmentImportUnconfirmed };

export function confirmAttachmentImport<T>(
  creation: Promise<T>,
  afterLateConfirmation?: (value: T) => Promise<void>,
): Promise<T> {
  return confirmRuntimeCreation(creation, {
    checking: m.attachments_import_checking(),
    confirmed: m.attachments_import_confirmed(),
    refused: attachmentImportRefusalMessage,
    afterLateConfirmation,
  });
}

/** One visible attempt. The action requests cancellation; the result still
 * comes from the original publication (cancel cannot undo a finished write). */
export async function runCancellableAttachmentImport<T>(
  run: (signal: AbortSignal) => Promise<T>,
): Promise<T> {
  const controller = new AbortController();
  const notice = toast.loading(m.attachments_import_receiving(), {
    cancel: {
      label: m.attachments_import_cancel(),
      onClick: () => controller.abort(),
    },
  });
  try {
    return await run(controller.signal);
  } finally {
    toast.dismiss(notice);
  }
}
