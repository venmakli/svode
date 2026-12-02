import { useState } from "react";
import { Monitor } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { AddMachineDialog } from "./add-machine-dialog";
import { SettingsOwnerBlock } from "./settings-layout";

export function MachinesSection() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <SettingsOwnerBlock
        title={m.settings_machines_this_computer()}
        icon={<Monitor className="size-4" />}
      />
      <div>
        <AddMachineDialog
          trigger={<Button>{m.settings_machines_add()}</Button>}
          open={open}
          onOpenChange={setOpen}
        />
      </div>
    </>
  );
}
