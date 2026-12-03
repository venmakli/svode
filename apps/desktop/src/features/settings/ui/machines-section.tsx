import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { useSpaceActions, useSpace } from "@/features/space";
import { AddMachineDialog } from "./add-machine-dialog";
import { MachineBlock } from "./machine-block";
import type {
  SshSavedMachine,
  SshSavedTarget,
  MachineIntent,
} from "../api/machine-api";
import type { SettingsLeaveGuard } from "../model/settings-destination";
import { useSavedMachines } from "../hooks/use-saved-machines";

export function MachinesSection({
  focusMachineId,
  focusProfile,
  registerLeaveGuard,
}: {
  focusMachineId?: string;
  focusProfile?: boolean;
  registerLeaveGuard?: (guard: SettingsLeaveGuard) => () => void;
} = {}) {
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<{
    machine: SshSavedMachine;
    target?: SshSavedTarget;
  } | null>(null);
  const { openRoot } = useSpaceActions();
  const loadRootSpaces = useSpace((state) => state.loadRootSpaces);
  const navigate = useNavigate();
  const { machines, error, refresh, revision } = useSavedMachines();
  const profileGuards = useRef(new Set<SettingsLeaveGuard>());
  const registerProfileGuard = useCallback((guard: SettingsLeaveGuard) => {
    profileGuards.current.add(guard);
    return () => {
      profileGuards.current.delete(guard);
    };
  }, []);
  useLayoutEffect(
    () =>
      registerLeaveGuard?.(() =>
        [...profileGuards.current].every((guard) => guard()),
      ),
    [registerLeaveGuard],
  );

  async function openProject(key: string) {
    await loadRootSpaces();
    const opened = await openRoot(key);
    if (opened) void navigate({ to: "/space" });
    return opened;
  }

  function changeOpen(next: boolean) {
    setOpen(next);
    if (!next) {
      setSelected(null);
      refresh();
    }
  }
  function openSaved(machine: SshSavedMachine, target: SshSavedTarget) {
    setSelected({ machine, target });
    setOpen(true);
  }
  function connect(machine: SshSavedMachine) {
    openSaved(machine, { savedMachine: machine.machine.id });
  }
  function editAddress(machine: SshSavedMachine) {
    openSaved(machine, {
      savedMachine: machine.machine.id,
      changeAddress: true,
    });
  }
  function manage(machine: SshSavedMachine, intent: MachineIntent) {
    openSaved(machine, {
      savedMachine: machine.machine.id,
      machineIntent: intent,
    });
  }

  function inspectUpdate(machine: SshSavedMachine) {
    setSelected({ machine });
    setOpen(true);
  }

  const handlers = {
    onInspectUpdate: inspectUpdate,
    onConnect: connect,
    onEditAddress: editAddress,
    onManage: manage,
    onRefreshCatalog: refresh,
  };
  return (
    <>
      <MachineBlock machine={null} catalogRevision={revision} {...handlers} />
      {machines.map((saved) => (
        <MachineBlock
          key={`${saved.machine.id}:${focusMachineId === saved.machine.id}`}
          machine={saved}
          focused={focusMachineId === saved.machine.id}
          focusProfile={focusProfile && focusMachineId === saved.machine.id}
          registerProfileGuard={registerProfileGuard}
          catalogRevision={revision}
          {...handlers}
        />
      ))}
      {error && (
        <div role="alert" className="text-destructive text-sm">
          {error}
          <Button variant="ghost" onClick={refresh}>
            {m.app_retry()}
          </Button>
        </div>
      )}
      <div>
        <AddMachineDialog
          key={
            selected
              ? `${selected.machine.machine.id}:${JSON.stringify(selected.target)}`
              : "new"
          }
          trigger={
            <Button onClick={() => setSelected(null)}>
              {m.settings_machines_add()}
            </Button>
          }
          open={open}
          onOpenChange={changeOpen}
          target={selected?.target}
          targetAddress={selected?.machine.address}
          onProjectReady={openProject}
        />
      </div>
    </>
  );
}
