import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogHeader,
  DialogDescription,
  DialogFooter,
} from "@/components/ui/dialog";
import { Alert, AlertDescription } from "@/components/ui/alert";
import type { LifecycleStatusDto } from "../api/machine-api";
import { useLocalMachineStop } from "../hooks/use-machine-actions";
import { MachineWorkInventory } from "./machine-work-inventory";

export function LocalMachineStopDialog({
  status,
  onClose,
  onRefresh,
}: {
  status: LifecycleStatusDto;
  onClose: () => void;
  onRefresh: () => void;
}) {
  const flow = useLocalMachineStop(status, onRefresh);
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !flow.pending) onClose();
      }}
    >
      <DialogContent className="sm:max-w-[440px] max-h-[calc(100%-2rem)] flex flex-col">
        <DialogHeader>
          <DialogTitle>{m.settings_machines_stop()}</DialogTitle>
          <DialogDescription>
            {m.settings_machines_this_computer()}
          </DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-3 overflow-y-auto min-h-0">
          {flow.requested ? (
            <p role="status" className="text-sm">
              {m.settings_machines_stop_requested()}
            </p>
          ) : (
            <>
              {flow.changed && (
                <Alert>
                  <AlertDescription>
                    {m.settings_machines_inventory_changed()}
                  </AlertDescription>
                </Alert>
              )}
              <h3 className="font-medium text-sm">
                {m.settings_machines_live_work()}
              </h3>
              {!!flow.status.work.length && (
                <p className="text-sm">
                  {m.settings_machines_stop_work_note()}
                </p>
              )}
              <MachineWorkInventory work={flow.status.work} />
            </>
          )}
          {flow.error && (
            <p role="alert" className="text-sm text-destructive">
              {flow.error}
            </p>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" disabled={flow.pending} onClick={onClose}>
            {flow.requested || flow.error
              ? m.settings_tools_close()
              : m.settings_cancel()}
          </Button>
          {!flow.requested && !flow.error && (
            <Button
              variant="destructive"
              disabled={flow.pending || flow.status.stopping}
              onClick={() => void flow.confirm()}
            >
              {m.settings_machines_stop()}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
