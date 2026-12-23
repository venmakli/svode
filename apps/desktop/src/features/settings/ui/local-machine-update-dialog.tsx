import { useState } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { Alert, AlertDescription } from "@/components/ui/alert";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogHeader,
  DialogDescription,
  DialogFooter,
  DialogTrigger,
} from "@/components/ui/dialog";
import { useLocalMachineUpdate } from "../hooks/use-local-machine-update";
import { MachineWorkInventory } from "./machine-work-inventory";

export function LocalMachineUpdate({
  onUpdated,
  showInventory = false,
}: {
  onUpdated: () => void;
  showInventory?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const { inventory, changed, failed, confirming, confirm } =
    useLocalMachineUpdate(() => {
      setOpen(false);
      onUpdated();
    });

  const problem = failed
    ? m.local_runtime_status_failed()
    : inventory?.outcome === "blocked"
      ? m.local_runtime_blocked()
      : inventory?.outcome === "check_status"
        ? m.local_runtime_check()
        : null;
  const waiting = !problem && inventory?.outcome === "waiting";
  const list = inventory && "work" in inventory && (
    <MachineWorkInventory work={inventory.work} />
  );
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {!inventory && !failed && (
        <p role="status" className="text-sm">
          {m.settings_machines_checking_status()}
        </p>
      )}
      {inventory?.outcome === "updating" && (
        <p role="status">{m.local_runtime_restarting()}</p>
      )}
      {showInventory && list}
      {problem && !open && (
        <p role="alert" className="text-sm">
          {problem}
        </p>
      )}
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (!confirming) setOpen(next);
        }}
      >
        {waiting && (
          <DialogTrigger asChild>
            <Button className="self-center" size="sm">
              {m.settings_machines_update_now()}
            </Button>
          </DialogTrigger>
        )}
        <DialogContent
          className="flex max-h-[calc(100%-2rem)] flex-col sm:max-w-[440px]"
          showCloseButton={!confirming}
        >
          <DialogHeader>
            <DialogTitle>{m.settings_machines_interrupt_heading()}</DialogTitle>
            <DialogDescription>
              {m.settings_machines_interrupt_description()}
            </DialogDescription>
          </DialogHeader>
          <div className="flex min-h-0 flex-col gap-3 overflow-y-auto">
            {changed && waiting && (
              <Alert>
                <AlertDescription>
                  {m.settings_machines_inventory_changed()}
                </AlertDescription>
              </Alert>
            )}
            {problem && (
              <p role="alert" className="text-sm">
                {problem}
              </p>
            )}
            {list}
          </div>
          <DialogFooter>
            <Button
              variant="outline"
              disabled={confirming}
              onClick={() => setOpen(false)}
            >
              {problem ? m.settings_tools_close() : m.settings_cancel()}
            </Button>
            {waiting && (
              <Button
                variant="destructive"
                disabled={confirming}
                onClick={() => void confirm()}
              >
                {m.settings_machines_interrupt_action()}
              </Button>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
