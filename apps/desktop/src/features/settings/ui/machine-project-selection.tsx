import {
  RemoteProjectForm,
  type ProjectProvisionRequest,
} from "@/features/project-provisioning";
import type { ProvisionKey } from "../api/machine-api";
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
  linkOnly = false,
  onOpenProject,
  onClose,
  draft,
  onProvision,
  onCheck,
  onForget,
}: {
  step: Extract<SshInspectionEventDto, { kind: "projects" }>;
  linkOnly?: boolean;
  onOpenProject: (selection: SshProjectSelection) => void;
  onClose: () => void;
  draft?: ProjectProvisionRequest;
  onProvision: (request: ProjectProvisionRequest) => void;
  onCheck: (key: ProvisionKey) => void;
  onForget: (key: ProvisionKey) => void;
}) {
  const [path, setPath] = useState("");
  const [mode, setMode] = useState<ProjectProvisionRequest["kind"] | null>(
    step.canProvision && !step.pending?.length ? (draft?.kind ?? null) : null,
  );
  if (mode)
    return (
      <RemoteProjectForm
        kind={mode}
        initial={draft?.kind === mode ? draft : undefined}
        machine={step.machine.name}
        notice={step.notice}
        onSubmit={onProvision}
        onCancel={() => setMode(null)}
      />
    );

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!linkOnly && path.trim())
      onOpenProject({ kind: "path", path: path.trim() });
  }

  return (
    <form onSubmit={submit} className="flex min-h-0 flex-col gap-4">
      <div className="grid min-h-0 gap-3 overflow-y-auto">
        <p className="text-sm">
          {linkOnly
            ? m.project_copies_choose_project()
            : m.settings_machines_select_project({
                machine: step.machine.name,
              })}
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
        {!linkOnly &&
          (step.canProvision ? (
            <div className="flex flex-wrap gap-2">
              <Button
                type="button"
                variant="outline"
                onClick={() => setMode("create")}
              >
                {m.project_new_title()}
              </Button>
              <Button
                type="button"
                variant="outline"
                onClick={() => setMode("clone")}
              >
                {m.home_clone_title()}
              </Button>
            </div>
          ) : (
            <p className="text-sm text-muted-foreground">
              {m.project_machine_provision_unavailable()}
            </p>
          ))}
        {!linkOnly && !!step.pending?.length && (
          <div className="grid gap-2">
            <p className="text-sm">{m.project_machine_check_previous()}</p>
            {step.pending.map((pending) => (
              <div key={pending.key.key} className="grid gap-1 text-sm">
                <span className="wrap-break-word">{pending.path}</span>
                <div className="flex flex-wrap gap-2">
                  <Button
                    type="button"
                    variant="outline"
                    disabled={!step.canProvision}
                    onClick={() => onCheck(pending.key)}
                  >
                    {m.project_machine_check()}
                  </Button>
                  {step.unknownKey?.key === pending.key.key &&
                    step.unknownKey.instanceId === pending.key.instanceId && (
                      <Button
                        variant="ghost"
                        type="button"
                        disabled={!step.canProvision}
                        onClick={() => onForget(pending.key)}
                      >
                        {m.project_machine_forget_check()}
                      </Button>
                    )}
                </div>
              </div>
            ))}
          </div>
        )}
        {!linkOnly && (
          <>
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
          </>
        )}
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
        {!linkOnly && (
          <Button type="submit" disabled={!path.trim()}>
            {m.settings_machines_open_project()}
          </Button>
        )}
      </DialogFooter>
    </form>
  );
}
