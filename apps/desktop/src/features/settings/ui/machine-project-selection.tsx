import { useState, type FormEvent } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import type {
  SshInspectionEventDto,
  SshProjectSelection,
} from "../api/machine-api";

export function MachineProjectSelection({
  step,
  onOpenProject,
  onClose,
}: {
  step: Extract<SshInspectionEventDto, { kind: "projects" }>;
  onOpenProject: (selection: SshProjectSelection) => void;
  onClose: () => void;
}) {
  const [path, setPath] = useState("");
  function submit(event: FormEvent) {
    event.preventDefault();
    if (path.trim()) onOpenProject({ kind: "path", path: path.trim() });
  }

  return (
    <form onSubmit={submit} className="flex min-h-0 flex-col gap-4">
      <div className="grid min-h-0 gap-3 overflow-y-auto">
        <p className="text-sm">
          {m.settings_machines_select_project({ machine: step.machine.name })}
        </p>
        {step.projects.length > 0 ? (
          <div className="grid gap-1">
            {step.projects.map((project, index) => (
              <Button
                key={project.address.projectId}
                autoFocus={index === 0}
                type="button"
                variant="outline"
                className="h-auto justify-start whitespace-normal text-left wrap-break-word min-w-0"
                onClick={() =>
                  onOpenProject({
                    kind: "registered",
                    address: project.address,
                  })
                }
              >
                {project.path}
              </Button>
            ))}
          </div>
        ) : (
          <p className="text-sm text-muted-foreground">
            {m.settings_machines_no_projects()}
          </p>
        )}
        <Label htmlFor="ssh-project-path">
          {m.settings_machines_project_path()}
        </Label>
        <Input
          id="ssh-project-path"
          autoFocus={step.projects.length === 0}
          value={path}
          onChange={(event) => setPath(event.target.value)}
          placeholder="/home/user/project"
        />
        {step.notice && (
          <p role="alert" className="text-destructive text-sm wrap-break-word">
            {step.notice}
          </p>
        )}
      </div>
      <DialogFooter>
        <Button variant="outline" type="button" onClick={onClose}>
          {m.settings_machines_later()}
        </Button>
        <Button type="submit" disabled={!path.trim()}>
          {m.settings_machines_open_project()}
        </Button>
      </DialogFooter>
    </form>
  );
}
