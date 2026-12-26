import { useLayoutEffect, useState } from "react";
import {
  leaveProjectCreation,
  projectCheckLabel,
} from "../hooks/use-home-provisioning";
import {
  ProjectMachineSelect,
  RemoteProjectForm,
  type ProjectProvisionRequest,
  type SshSavedMachine,
} from "@/features/project-provisioning";
import * as m from "@/paraglide/messages.js";
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { FolderOpen } from "lucide-react";
import { useCloneProjectDialog } from "../hooks/use-clone-project-dialog";
import type { CloneProjectSubmit } from "../model/root-project";

interface CloneProjectDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onSubmit: CloneProjectSubmit;
  machines?: SshSavedMachine[];
  onRemote?: (
    machine: SshSavedMachine,
    request: ProjectProvisionRequest,
  ) => void;
}

export function CloneProjectDialog({
  open,
  onOpenChange,
  onSubmit,
  machines = [],
  onRemote,
}: CloneProjectDialogProps) {
  const [machineId, setMachineId] = useState("local");
  const {
    handleBrowseFolder,
    handleOpenChange,
    handleSubmit,
    pending,
    isValid,
    repoName,
    setTargetFolder,
    setUrl,
    targetExists,
    targetFolder,
    targetPath,
    trimmedUrl,
    url,
    urlValid,
  } = useCloneProjectDialog({
    onOpenChange,
    onSubmit,
    enabled: open && machineId === "local",
  });

  useLayoutEffect(() => {
    if (open) leaveProjectCreation();
  }, [open, machineId, url, targetFolder]);
  const remote = machines.find((item) => item.machine.id === machineId);
  const where = (
    <ProjectMachineSelect
      machines={machines}
      machineId={machineId}
      onChange={setMachineId}
    />
  );
  function changeOpen(next: boolean) {
    if (!next) setMachineId("local");
    handleOpenChange(next);
  }

  if (remote && onRemote) {
    return (
      <Dialog open={open} onOpenChange={changeOpen}>
        <DialogContent className="sm:max-w-[400px] max-h-[calc(100%-2rem)] flex flex-col">
          <DialogHeader>
            <DialogTitle>{m.home_clone_title()}</DialogTitle>
          </DialogHeader>
          <RemoteProjectForm
            key={remote.machine.id}
            kind="clone"
            machine={remote.machine.name}
            before={where}
            onSubmit={(request) => {
              setMachineId("local");
              handleOpenChange(false);
              onRemote(remote, request);
            }}
            onCancel={() => changeOpen(false)}
          />
        </DialogContent>
      </Dialog>
    );
  }
  if (machineId !== "local") {
    return (
      <Dialog open={open} onOpenChange={changeOpen}>
        <DialogContent className="sm:max-w-[400px]">
          <DialogHeader>
            <DialogTitle>{m.home_clone_title()}</DialogTitle>
          </DialogHeader>
          {where}
          <p role="alert" className="text-sm text-destructive">
            {m.project_machine_unavailable()}
          </p>
          <DialogFooter>
            <Button variant="outline" onClick={() => changeOpen(false)}>
              {m.project_cancel()}
            </Button>
            <Button onClick={() => setMachineId("local")}>
              {m.settings_machines_this_computer()}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }
  return (
    <Dialog open={open} onOpenChange={changeOpen}>
      <DialogContent className="sm:max-w-[400px]">
        <form
          onSubmit={(event) => {
            if (machineId === "local") handleSubmit(event);
            else event.preventDefault();
          }}
        >
          <DialogHeader>
            <DialogTitle>{m.home_clone_title()}</DialogTitle>
          </DialogHeader>

          <div className="grid gap-4 py-4">
            {where}
            <div className="grid gap-2">
              <Label htmlFor="clone-url">{m.home_clone_url_label()}</Label>
              <Input
                id="clone-url"
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                placeholder={m.home_clone_url_placeholder()}
                autoFocus
              />
              {trimmedUrl && !urlValid && (
                <p className="text-xs text-destructive">
                  {m.git_clone_url_invalid()}
                </p>
              )}
            </div>

            <div className="grid gap-2">
              <Label htmlFor="clone-target">
                {m.home_clone_target_label()}
              </Label>
              <div className="flex gap-2">
                <Input
                  id="clone-target"
                  value={targetFolder}
                  onChange={(e) => setTargetFolder(e.target.value)}
                  placeholder={m.home_clone_target_placeholder()}
                  className="flex-1"
                />
                <Button
                  type="button"
                  variant="outline"
                  size="icon"
                  onClick={handleBrowseFolder}
                >
                  <FolderOpen className="h-4 w-4" />
                </Button>
              </div>
              {pending ? null : targetExists ? (
                <p className="text-xs text-destructive">
                  {m.git_clone_folder_exists({ slug: repoName })}
                </p>
              ) : targetPath ? (
                <p className="text-xs text-muted-foreground truncate">
                  → {targetPath}
                </p>
              ) : null}
            </div>
          </div>

          {projectCheckLabel(pending?.status) && (
            <p role="status" className="text-sm text-muted-foreground">
              {projectCheckLabel(pending?.status)}
            </p>
          )}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => changeOpen(false)}
            >
              {m.home_clone_cancel()}
            </Button>
            <Button
              type="submit"
              aria-disabled={pending && !pending.check}
              disabled={(!pending && !isValid) || machineId !== "local"}
            >
              {pending && pending.status !== "sending"
                ? m.page_save_check_outcome()
                : m.home_clone_action()}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
