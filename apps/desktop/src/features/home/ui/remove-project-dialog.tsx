import { useState } from "react";
import * as m from "@/paraglide/messages.js";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Checkbox } from "@/components/ui/checkbox";
import { Button } from "@/components/ui/button";
import { AddMachineDialog } from "@/features/settings";
import type { SpaceInfo } from "@/features/space";
import { useRemoteProjectRemoval } from "../hooks/use-remote-project-removal";

interface RemoveProjectDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onRemove: (deleteFiles: boolean, checkOnly?: boolean) => void | Promise<void>;
  remoteProject?: SpaceInfo;
  localCopyName?: string;
}

/** Confirms removing a project from the list, optionally with its files. */
export function RemoveProjectDialog({
  open,
  onOpenChange,
  onRemove,
  remoteProject,
  localCopyName,
}: RemoveProjectDialogProps) {
  const [deleteFiles, setDeleteFiles] = useState(false);
  const remote = useRemoteProjectRemoval(onRemove, () => onOpenChange(false));
  const locked = remote.pending || remote.authenticating;

  return (
    <>
      <AlertDialog
        open={open}
        onOpenChange={(next) => {
          if (locked) return;
          if (!next && !remote.unknown) {
            setDeleteFiles(false);
            remote.reset();
          }
          onOpenChange(next);
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{m.project_delete_title()}</AlertDialogTitle>
            <AlertDialogDescription>
              {m.project_delete_description()}
            </AlertDialogDescription>
            {localCopyName && (
              <p className="text-sm font-medium break-words">
                {localCopyName} — {m.settings_machines_this_computer()}
              </p>
            )}
            {remoteProject && (
              <p className="text-sm font-medium break-words">
                {remoteProject.name} —{" "}
                {m.project_delete_on_host({
                  machine:
                    remoteProject.machineName ?? m.settings_machines_connect(),
                  address: remoteProject.machineAddress ?? "",
                })}
              </p>
            )}
          </AlertDialogHeader>
          <label className="flex cursor-pointer items-center gap-2 py-2">
            <Checkbox
              checked={deleteFiles}
              disabled={locked || remote.unknown}
              onCheckedChange={(checked) => setDeleteFiles(checked === true)}
            />
            <span className="text-sm text-destructive">
              {m.project_delete_files()}
            </span>
          </label>
          {remoteProject && remote.work && (
            <div role="status" className="min-h-0 space-y-2 text-sm">
              <p>{m.project_delete_live_work()}</p>
              <ul className="max-h-48 overflow-y-auto rounded-md border p-2 space-y-1">
                {remote.work.map((work) => (
                  <li key={work.id} className="break-words">
                    {work.kind === "agent_turn"
                      ? m.project_delete_agent_work({ agent: work.agent })
                      : work.operation}
                    {work.kind === "agent_turn" ? (
                      <span className="block text-muted-foreground">
                        {work.cwd}
                        {work.session && (
                          <span className="block">
                            {work.session.sessionId}
                          </span>
                        )}
                      </span>
                    ) : work.address.scope === "space" &&
                      work.address.spaceId ? (
                      <span className="block text-muted-foreground">
                        {work.address.spaceId}
                      </span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {remoteProject && remote.error && (
            <p role="alert" className="text-sm text-destructive break-words">
              {remote.error}
            </p>
          )}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={locked}>
              {m.project_cancel()}
            </AlertDialogCancel>
            {remoteProject ? (
              <Button
                variant={remote.unknown ? "default" : "destructive"}
                disabled={locked}
                onClick={remote.authenticate}
              >
                {remote.unknown
                  ? m.page_save_check_outcome()
                  : remote.work
                    ? m.project_delete_retry()
                    : m.project_delete_confirm()}
              </Button>
            ) : (
              <AlertDialogAction
                className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                onClick={() => onRemove(deleteFiles)}
              >
                {m.project_delete_confirm()}
              </AlertDialogAction>
            )}
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      {remoteProject && remote.authenticating && (
        <AddMachineDialog
          open
          target={{ savedCopy: remoteProject.id, registryOnly: true }}
          onOpenChange={(next) => {
            if (!next) remote.cancelAuthentication();
          }}
          onProjectReady={(key) =>
            key === remoteProject.id
              ? remote.ready(deleteFiles)
              : Promise.resolve(false)
          }
        />
      )}
    </>
  );
}
