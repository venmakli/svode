import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import * as m from "@/paraglide/messages.js";

export function RoutineRestartDialog({
  itemId,
  name,
  initiator,
  pending,
  cancel,
  confirm,
}: {
  itemId: string;
  name: string;
  initiator: HTMLElement | null;
  pending: boolean;
  cancel(): void;
  confirm(): Promise<void>;
}) {
  return (
    <AlertDialog
      open
      onOpenChange={(open) => {
        if (!open && !pending) cancel();
      }}
    >
      <AlertDialogContent
        onCloseAutoFocus={(event) => {
          // A menu item disappears when selected. The card can also replace
          // Run now with Open session while the warning is visible.
          const target = restartFocusTarget(initiator, itemId);
          if (target) {
            event.preventDefault();
            target.focus();
          }
        }}
      >
        <AlertDialogHeader>
          <AlertDialogTitle className="min-w-0 [overflow-wrap:anywhere]">
            {m.routines_restart_title({ name })}
          </AlertDialogTitle>
          <AlertDialogDescription>
            {m.routines_restart_warning()}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={pending}>
            {m.routines_cancel()}
          </AlertDialogCancel>
          <AlertDialogAction
            disabled={pending}
            onClick={(event) => {
              event.preventDefault();
              void confirm().catch(() => undefined);
            }}
          >
            {pending ? m.routines_starting() : m.routines_restart_confirm()}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function restartFocusTarget(initiator: HTMLElement | null, itemId: string) {
  if (
    initiator?.isConnected &&
    initiator !== document.body &&
    !initiator.matches(":disabled")
  ) {
    return initiator;
  }
  const surfaces = document.querySelectorAll<HTMLElement>(
    "[data-routine-run-tool], [data-collection-row]",
  );
  for (const surface of surfaces) {
    if (surface.dataset.routineRunTool === itemId) {
      return surface.querySelector<HTMLElement>("button:not(:disabled)");
    }
    if (surface.dataset.collectionRow === itemId) {
      return (
        surface.querySelector<HTMLElement>(
          '[data-collection-action="open-routine-session"]:not(:disabled), [data-collection-action="run-routine"]:not(:disabled), button[aria-haspopup="menu"]',
        ) ?? surface
      );
    }
  }
}
