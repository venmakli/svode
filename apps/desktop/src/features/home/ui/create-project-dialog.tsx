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
import { Textarea } from "@/components/ui/textarea";
import { EmojiPicker } from "@/components/ui/emoji-picker";
import { FolderOpen } from "lucide-react";
import { useCreateProjectDialog } from "../hooks/use-create-project-dialog";
import type { CreateProjectSubmit } from "../model/root-project";

interface CreateProjectDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onSubmit: CreateProjectSubmit;
  machines?: SshSavedMachine[];
  onRemote?: (
    machine: SshSavedMachine,
    request: ProjectProvisionRequest,
  ) => void;
}

export function CreateProjectDialog({
  open,
  onOpenChange,
  onSubmit,
  machines = [],
  onRemote,
}: CreateProjectDialogProps) {
  const {
    description,
    folderPath,
    handleBrowseFolder,
    handleOpenChange,
    handleSubmit,
    pending,
    icon,
    isValid,
    name,
    setDescription,
    setFolderPath,
    setIcon,
    setName,
  } = useCreateProjectDialog({ onOpenChange, onSubmit });

  const [machineId, setMachineId] = useState("local");
  useLayoutEffect(() => {
    if (open) leaveProjectCreation();
  }, [open, machineId, folderPath, name, icon, description]);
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
            <DialogTitle>{m.project_new_title()}</DialogTitle>
          </DialogHeader>
          <RemoteProjectForm
            key={remote.machine.id}
            kind="create"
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
            <DialogTitle>{m.project_new_title()}</DialogTitle>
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
            <DialogTitle>{m.project_new_title()}</DialogTitle>
          </DialogHeader>

          <div className="grid gap-4 py-4">
            {where}
            {/* Name + icon */}
            <div className="grid gap-2">
              <Label htmlFor="project-name">{m.project_name_label()}</Label>
              <div className="flex gap-2">
                <EmojiPicker value={icon} onChange={setIcon} size="sm" />
                <Input
                  id="project-name"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder={m.project_name_placeholder()}
                  autoFocus
                />
              </div>
            </div>

            {/* Folder picker */}
            <div className="grid gap-2">
              <Label htmlFor="project-folder">{m.project_folder_label()}</Label>
              <div className="flex gap-2">
                <Input
                  id="project-folder"
                  value={folderPath}
                  onChange={(e) => setFolderPath(e.target.value)}
                  placeholder={m.project_folder_placeholder()}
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
            </div>

            {/* Description */}
            <div className="grid gap-2">
              <Label htmlFor="project-description">
                {m.project_description_label()}
              </Label>
              <Textarea
                id="project-description"
                value={description}
                onChange={(e) => setDescription(e.target.value)}
                placeholder={m.project_description_placeholder()}
                rows={3}
              />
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
              {m.project_cancel()}
            </Button>
            <Button
              type="submit"
              aria-disabled={pending && !pending.check}
              disabled={(!pending && !isValid) || machineId !== "local"}
            >
              {pending && pending.status !== "sending"
                ? m.page_save_check_outcome()
                : m.project_create()}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
