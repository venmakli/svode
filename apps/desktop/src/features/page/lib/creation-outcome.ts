import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  RuntimeCopySupersededError,
  RuntimeCreationNeedsCheck,
} from "@/platform/runtime/client";
import { takenNameMessage } from "./taken-name-error";

/** Caller feedback is already open, but a creation has no confirmed result yet. */
export class PageCreationUnconfirmed extends Error {}

function isDefiniteRefusal(error: unknown): boolean {
  // Runtime operation failures cross the platform boundary as domain evidence.
  return !!error && typeof error === "object" && "kind" in error;
}

export async function confirmPageCreation<T>(creation: Promise<T>): Promise<T> {
  try {
    return await creation;
  } catch (error) {
    if (error instanceof RuntimeCopySupersededError) {
      throw new PageCreationUnconfirmed(error.message, { cause: error });
    }
    if (!(error instanceof RuntimeCreationNeedsCheck)) throw error;

    const notice = toast.loading(m.runtime_creation_checking());
    try {
      const value = await error.check<T>();
      toast.dismiss(notice);
      return value;
    } catch (issue) {
      if (issue instanceof RuntimeCopySupersededError) {
        toast.dismiss(notice);
        throw new PageCreationUnconfirmed(issue.message, { cause: issue });
      }
      if (isDefiniteRefusal(issue)) {
        toast.dismiss(notice);
        throw issue;
      }
    }

    let checking = false;
    const checkAgain = async () => {
      if (checking) return;
      checking = true;
      toast.loading(m.runtime_creation_checking(), { id: notice });
      try {
        await error.check();
        // This resolves a past action. The user keeps their current selection.
        toast.success(m.toast_page_created(), { id: notice });
      } catch (issue) {
        if (issue instanceof RuntimeCopySupersededError) {
          toast.dismiss(notice);
        } else if (isDefiniteRefusal(issue)) {
          toast.error(
            takenNameMessage(issue, null) ?? m.runtime_creation_check_refused(),
            { id: notice },
          );
        } else {
          showUnknown();
        }
      } finally {
        checking = false;
      }
    };
    const showUnknown = () => {
      toast.warning(m.runtime_error_outcome_unknown(), {
        id: notice,
        duration: Infinity,
        action: {
          label: m.page_save_check_outcome(),
          onClick: (event) => {
            event.preventDefault();
            void checkAgain();
          },
        },
      });
    };
    showUnknown();
    throw new PageCreationUnconfirmed(m.runtime_error_outcome_unknown(), {
      cause: error,
    });
  }
}
