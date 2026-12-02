import { useState } from "react";
import { Monitor, Server } from "lucide-react";
import { useNavigate } from "@tanstack/react-router";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { useSpaceActions, useSpace } from "@/features/space";
import { AddMachineDialog } from "./add-machine-dialog";
import { SettingsOwnerBlock } from "./settings-layout";
import type { SshSavedMachine } from "../api/machine-api";
import { useSavedMachines } from "../hooks/use-saved-machines";

export function MachinesSection() {
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<SshSavedMachine | null>(null);
  const { openRoot } = useSpaceActions();
  const loadRootSpaces = useSpace((state) => state.loadRootSpaces);
  const navigate = useNavigate();

  const { machines, error, refresh } = useSavedMachines();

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
      void refresh();
    }
  }

  return (
    <>
      <SettingsOwnerBlock
        title={m.settings_machines_this_computer()}
        icon={<Monitor className="size-4" />}
      />
      {machines.map((saved) => (
        <SettingsOwnerBlock
          key={saved.machine.id}
          title={saved.machine.name}
          icon={<Server className="size-4" />}
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-sm text-muted-foreground wrap-break-word">
              {saved.address}
            </span>
            <Button
              variant="outline"
              onClick={() => {
                setSelected(saved);
                setOpen(true);
              }}
            >
              {m.settings_machines_connect()}
            </Button>
          </div>
        </SettingsOwnerBlock>
      ))}
      {error && (
        <div role="alert" className="text-destructive text-sm">
          {error}
          <Button variant="ghost" onClick={() => void refresh()}>
            {m.app_retry()}
          </Button>
        </div>
      )}
      <div>
        <AddMachineDialog
          key={selected?.machine.id ?? "new"}
          trigger={
            <Button onClick={() => setSelected(null)}>
              {m.settings_machines_add()}
            </Button>
          }
          open={open}
          onOpenChange={changeOpen}
          target={selected ? { savedMachine: selected.machine.id } : undefined}
          targetAddress={selected?.address}
          onProjectReady={openProject}
        />
      </div>
    </>
  );
}
