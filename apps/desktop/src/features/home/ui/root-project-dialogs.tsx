import { useState } from "react";
import {
  useProjectMachines,
  type SshSavedMachine,
  type ProjectProvisionRequest,
} from "@/features/project-provisioning";
import { AddMachineDialog } from "@/features/settings";
import { CloneProjectDialog } from "./clone-project-dialog";
import { CreateProjectDialog } from "./create-project-dialog";
import {
  GitRemoteAuthDialog,
  type GitAuthChallenge,
  type GitCredentialTarget,
} from "@/features/git";
import type {
  CloneProjectSubmit,
  CreateProjectSubmit,
} from "../model/root-project";

interface RootProjectDialogsProps {
  remoteCopy?: string | null;
  closeRemoteCopy?: () => void;
  openPreparedRemoteCopy?: (key: string) => Promise<boolean>;
  openPreparedProvision: (key: string) => Promise<boolean>;
  cloneAuthChallenge: GitAuthChallenge | null;
  cloneAuthTarget?: GitCredentialTarget | null;
  cloneAuthError: string | null;
  cloneAuthOpen: boolean;
  cloneAuthSaving: boolean;
  cloneOpen: boolean;
  createOpen: boolean;
  onCloneAuthOpenChange: (open: boolean) => void;
  onCloneAuthSaveAndRetry: () => Promise<void>;
  onCloneOpenChange: (open: boolean) => void;
  onCloneProject: CloneProjectSubmit;
  onCreateOpenChange: (open: boolean) => void;
  onCreateProject: CreateProjectSubmit;
}

export function RootProjectDialogs({
  remoteCopy,
  closeRemoteCopy,
  openPreparedRemoteCopy,
  openPreparedProvision,
  cloneAuthChallenge,
  cloneAuthTarget,
  cloneAuthError,
  cloneAuthOpen,
  cloneAuthSaving,
  cloneOpen,
  createOpen,
  onCloneAuthOpenChange,
  onCloneAuthSaveAndRetry,
  onCloneOpenChange,
  onCloneProject,
  onCreateOpenChange,
  onCreateProject,
}: RootProjectDialogsProps) {
  const machines = useProjectMachines(createOpen || cloneOpen);
  const [provision, setProvision] = useState<{
    machine: SshSavedMachine;
    request: ProjectProvisionRequest;
  } | null>(null);
  function openProvision(
    machine: SshSavedMachine,
    request: ProjectProvisionRequest,
  ) {
    setProvision({ machine, request });
  }
  return (
    <>
      {provision && (
        <AddMachineDialog
          key={provision.machine.machine.id}
          open
          target={{ savedMachine: provision.machine.machine.id }}
          targetAddress={provision.machine.address}
          initialProvision={provision.request}
          onOpenChange={(open) => {
            if (!open) setProvision(null);
          }}
          onProjectReady={openPreparedProvision}
        />
      )}

      {remoteCopy && (
        <AddMachineDialog
          key={remoteCopy}
          open
          target={{ savedCopy: remoteCopy }}
          onOpenChange={(open) => {
            if (!open) closeRemoteCopy?.();
          }}
          onProjectReady={openPreparedRemoteCopy}
        />
      )}
      <CreateProjectDialog
        open={createOpen}
        onOpenChange={onCreateOpenChange}
        onSubmit={onCreateProject}
        machines={machines}
        onRemote={openProvision}
      />
      <CloneProjectDialog
        open={cloneOpen}
        onOpenChange={onCloneOpenChange}
        onSubmit={onCloneProject}
        machines={machines}
        onRemote={openProvision}
      />
      <GitRemoteAuthDialog
        open={cloneAuthOpen}
        challenge={cloneAuthChallenge}
        target={cloneAuthTarget}
        saving={cloneAuthSaving}
        error={cloneAuthError}
        onOpenChange={onCloneAuthOpenChange}
        onSaveAndRetry={onCloneAuthSaveAndRetry}
      />
    </>
  );
}
