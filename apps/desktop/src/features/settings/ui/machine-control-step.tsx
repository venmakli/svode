import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { Alert, AlertDescription } from "@/components/ui/alert";
import * as m from "@/paraglide/messages.js";
import type { SshInspectionAction } from "../api/machine-api";
import type { SshInspectionStep } from "../hooks/use-ssh-inspection";
import { desiredMode, machineModeLabel } from "../model/machine-facts";
import { MachineWorkFacts } from "./machine-work-facts";
import { MachineWorkInventory } from "./machine-work-inventory";

export function MachineControlStep({
  step,
  onAction,
  onClose,
}: {
  step: Extract<SshInspectionStep, { kind: "manage_machine" }>;
  onAction: (action: SshInspectionAction) => void;
  onClose: () => void;
}) {
  const { report, intent } = step;
  const mode = intent === "mode" ? desiredMode(report) : null;
  const status = report.lifecycle;
  const canStop = intent === "stop" && status && !status.stopping;
  return (
    <>
      <div className="flex flex-col min-h-0 overflow-y-auto gap-4">
        <MachineWorkFacts report={report} />
        {intent === "mode" && mode && (
          <p className="text-sm">
            {m.settings_machines_mode_change_note({
              mode: machineModeLabel(mode),
            })}
          </p>
        )}
        {intent === "mode" && !mode && (
          <Alert>
            <AlertDescription>
              {m.settings_machines_mode_unavailable()}
            </AlertDescription>
          </Alert>
        )}
        {intent === "stop" && !canStop && (
          <p className="text-sm text-muted-foreground">
            {m.settings_machines_stop_unavailable()}
          </p>
        )}
        {(mode || canStop) && status && (
          <div className="flex flex-col gap-2">
            {step.inventoryChanged && (
              <Alert>
                <AlertDescription>
                  {m.settings_machines_inventory_changed()}
                </AlertDescription>
              </Alert>
            )}
            <h3 className="font-medium text-sm">
              {m.settings_machines_live_work()}
            </h3>
            {!!status.work.length && (
              <p className="text-sm">{m.settings_machines_stop_work_note()}</p>
            )}
            <MachineWorkInventory work={status.work} />
          </div>
        )}
      </div>
      <DialogFooter className="flex-wrap">
        <Button variant="outline" onClick={onClose}>
          {m.settings_cancel()}
        </Button>
        <Button variant="outline" onClick={() => onAction({ kind: "refresh" })}>
          {m.settings_machines_check_status()}
        </Button>
        {canStop && (
          <Button
            variant="destructive"
            onClick={() =>
              onAction({
                kind: "stop_machine",
                confirmation: status.confirmation,
              })
            }
          >
            {m.settings_machines_stop()}
          </Button>
        )}
        {mode && (
          <Button
            variant={status?.work.length ? "destructive" : "default"}
            onClick={() =>
              onAction({
                kind: "set_machine_mode",
                mode,
                confirmation: status?.confirmation ?? null,
              })
            }
          >
            {m.settings_machines_change_mode_to({
              mode: machineModeLabel(mode),
            })}
          </Button>
        )}
      </DialogFooter>
    </>
  );
}
