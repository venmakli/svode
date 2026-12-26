import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  RuntimeCopySupersededError,
  RuntimeCreationNeedsCheck,
  RuntimeCreationRunning,
} from "@/platform/runtime/client";

/** Caller feedback is already open, but a creation has no confirmed result yet. */
export class RuntimeCreationUnconfirmed extends Error {}

function isDefiniteRefusal(error: unknown): boolean {
  // Runtime operation failures cross the platform boundary as domain evidence.
  return !!error && typeof error === "object" && "kind" in error;
}

export async function confirmRuntimeCreation<T>(
  creation: Promise<T>,
  copy: {
    checking: string;
    description?: string;
    running?: string;
    unknown?: string;
    onChecking?(): void;
    onPending?(check: () => Promise<void>, running: boolean): void;
    confirmed: string;
    refused(error: unknown): string;
    afterLateConfirmation?(value: T): Promise<void>;
    /** Releases the originating action only after its late outcome is known. */
    onLateSettled?(): void;
  },
): Promise<T> {
  try {
    return await creation;
  } catch (error) {
    if (error instanceof RuntimeCopySupersededError) {
      throw new RuntimeCreationUnconfirmed(error.message, { cause: error });
    }
    if (!(error instanceof RuntimeCreationNeedsCheck)) throw error;

    copy.onChecking?.();
    const notice = toast.loading(copy.checking, {
      description: copy.description,
    });
    let running = false;
    try {
      const value = await error.check<T>();
      toast.dismiss(notice);
      return value;
    } catch (issue) {
      running = issue instanceof RuntimeCreationRunning;
      if (issue instanceof RuntimeCopySupersededError) {
        toast.dismiss(notice);
        throw new RuntimeCreationUnconfirmed(issue.message, { cause: issue });
      }
      if (isDefiniteRefusal(issue)) {
        toast.dismiss(notice);
        throw issue;
      }
    }

    let checking = false;
    let settled = false;
    const checkAgain = async () => {
      if (checking || settled) return;
      checking = true;
      copy.onChecking?.();
      toast.loading(copy.checking, {
        id: notice,
        description: copy.description,
        duration: undefined,
      });
      try {
        const value = await error.check<T>();
        settled = true;
        try {
          await copy.afterLateConfirmation?.(value);
        } catch (continuationError) {
          // The first creation is confirmed. Never turn a failure of its
          // separate follow-up action into another attempt at that action.
          if (
            continuationError instanceof RuntimeCreationUnconfirmed ||
            continuationError instanceof RuntimeCopySupersededError
          ) {
            toast.dismiss(notice);
          } else {
            toast.error(copy.refused(continuationError), {
              id: notice,
              action: undefined,
            });
          }
          return;
        }
        // This resolves a past action. The user keeps their current selection.
        toast.success(copy.confirmed, { id: notice, action: undefined });
      } catch (issue) {
        if (
          issue instanceof RuntimeCopySupersededError ||
          issue instanceof RuntimeCreationUnconfirmed
        ) {
          settled = true;
          toast.dismiss(notice);
        } else if (isDefiniteRefusal(issue)) {
          settled = true;
          toast.error(copy.refused(issue), { id: notice, action: undefined });
        } else {
          running = issue instanceof RuntimeCreationRunning;
          showPending();
        }
      } finally {
        checking = false;
        if (settled) copy.onLateSettled?.();
      }
    };
    const showPending = () => {
      copy.onPending?.(checkAgain, running);
      const message =
        running && copy.running
          ? copy.running
          : (copy.unknown ?? m.runtime_error_outcome_unknown());
      toast.warning(message, {
        id: notice,
        description: copy.description,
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
    showPending();
    throw new RuntimeCreationUnconfirmed(m.runtime_error_outcome_unknown(), {
      cause: error,
    });
  }
}
