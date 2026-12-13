import { useCallback, useState } from "react";
import { useSpace, useSpaceActions } from "@/features/space";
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
  const { loadRootSpaces, explicitHome, rootSpaces } = useSpace();
  const topologyLocked = rootSpaces.some(
    (project) => project.projectRestriction,
  );
  const { getWindowOpenIntent } = useSpaceActions();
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
      // A newly opened Home window is a deliberate startup intent. The
      // project list refresh itself never starts the local server.
      await getWindowOpenIntent();
      await loadRootSpaces();
      return false;
    }

    const opened = await openLastProject();
    if (!opened) {
      await loadRootSpaces();
    }
    return opened;
  }, [explicitHome, loadRootSpaces, openLastProject, getWindowOpenIntent]);
  const handleCreateProject = useCreateRootProject({
    openProject,
    setCreateDialogOpen,
  });
  const openFolder = useOpenRootProjectFolder({ openProject });
  const handleOpenProjectFolder = useCallback(async () => {
    if (!topologyLocked) await openFolder();
  }, [openFolder, topologyLocked]);
  const cloneProject = useCloneRootProject({ openProject, setCloneDialogOpen });
  const handleDeleteProject = useDeleteRootProject();

  return {
    cloneAuthTarget: cloneProject.credentialTarget,
    cloneAuthChallenge: cloneProject.authChallenge,
    cloneAuthError: cloneProject.authError,
    cloneAuthOpen: cloneProject.authOpen,
    cloneAuthSaving: cloneProject.authSaving,
    topologyLocked,
    cloneDialogOpen: !topologyLocked && cloneDialogOpen,
    cloningProject: cloneProject.cloningProject,
    createDialogOpen: !topologyLocked && createDialogOpen,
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
