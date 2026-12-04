import { useCallback, useState } from "react";
import { useSpace } from "@/features/space";
import { useCloneRootProject } from "./use-clone-root-project";
import { useCreateRootProject } from "./use-create-root-project";
import { useDeleteRootProject } from "./use-delete-root-project";
import { useOpenRootProjectFolder } from "./use-open-root-project-folder";
import { useRootProjectNavigation } from "./use-root-project-navigation";

interface UseRootProjectWorkflowInput {
  beforeRootOpen?: () => Promise<boolean>;
  onRootOpened?: () => void;
}

export function useRootProjectWorkflow({
  beforeRootOpen,
  onRootOpened,
}: UseRootProjectWorkflowInput = {}) {
  const { loadRootSpaces, explicitHome } = useSpace();
  const [createDialogOpen, setCreateDialogOpen] = useState(false);
  const [cloneDialogOpen, setCloneDialogOpen] = useState(false);
  const {
    openLastProject,
    openProject,
    remoteCopy,
    closeRemoteCopy,
    openPreparedRemoteCopy,
    openPreparedProvision,
  } = useRootProjectNavigation({
    beforeRootOpen,
    onRootOpened,
  });

  const initializeHome = useCallback(async () => {
    if (explicitHome) {
      await loadRootSpaces();
      return false;
    }

    const opened = await openLastProject();
    if (!opened) {
      await loadRootSpaces();
    }
    return opened;
  }, [explicitHome, loadRootSpaces, openLastProject]);
  const handleCreateProject = useCreateRootProject({
    openProject,
    setCreateDialogOpen,
  });
  const handleOpenProjectFolder = useOpenRootProjectFolder({ openProject });
  const cloneProject = useCloneRootProject({ openProject, setCloneDialogOpen });
  const handleDeleteProject = useDeleteRootProject();

  return {
    cloneAuthTarget: cloneProject.credentialTarget,
    cloneAuthChallenge: cloneProject.authChallenge,
    cloneAuthError: cloneProject.authError,
    cloneAuthOpen: cloneProject.authOpen,
    cloneAuthSaving: cloneProject.authSaving,
    cloneDialogOpen,
    cloningProject: cloneProject.cloningProject,
    createDialogOpen,
    explicitHome,
    handleCloneProject: cloneProject.handleCloneProject,
    handleCreateProject,
    handleDeleteProject,
    handleOpenProjectFolder,
    initializeHome,
    openProject,
    remoteCopy,
    closeRemoteCopy,
    openPreparedRemoteCopy,
    openPreparedProvision,
    saveCloneAuthAndRetry: cloneProject.saveAuthAndRetry,
    setCloneAuthOpen: cloneProject.setAuthDialogOpen,
    setCloneDialogOpen,
    setCreateDialogOpen,
  };
}
