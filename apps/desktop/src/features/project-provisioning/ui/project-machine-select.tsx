import * as m from "@/paraglide/messages.js";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import type { SshSavedMachine } from "@/platform/ssh/inspection-api";

/** Local remains the implicit choice until the owner has saved another machine. */
export function ProjectMachineSelect({
  machines,
  machineId,
  onChange,
}: {
  machines: SshSavedMachine[];
  machineId: string;
  onChange: (id: string) => void;
}) {
  if (machines.length === 0) return null;
  return (
    <div className="grid gap-2">
      <Label htmlFor="project-machine">{m.project_machine_where()}</Label>
      <Select value={machineId} onValueChange={onChange}>
        <SelectTrigger id="project-machine" className="w-full">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="local">
            {m.settings_machines_this_computer()}
          </SelectItem>
          {machines.map(({ machine, address }) => (
            <SelectItem key={machine.id} value={machine.id}>
              {machine.name} ({address})
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </div>
  );
}
