import { useCallback } from "react";
import { toast } from "sonner";
import {
  RuntimeOutcomeUnknownError,
  remoteActionFailureMessage,
} from "@/platform/runtime/client";
import { RuntimeCreationUnconfirmed } from "@/features/runtime-connection/recovery";
import * as m from "@/paraglide/messages.js";
import {
  gitBranchErrorMessage,
  trackSpaceCloneProgress,
  useGitStore,
} from "@/features/git";
import { cloneMissingSpace, removeMissingSpace } from "../api/space-actions";

export function useMissingSpaceClone(
  rootPath: string | null,
  loadSpaces: (rootPath: string) => Promise<void>,
) {
  const handleCloneMissing = useCallback(
    async (spaceId: string, spacePath: string) => {
      if (!rootPath) return;

      const progress = trackSpaceCloneProgress(spacePath);
      try {
        await cloneMissingSpace(
          { projectPath: rootPath, spaceId },
          progress.report,
        );
        await loadSpaces(rootPath);
        progress.complete();
      } catch (err) {
        if (err instanceof RuntimeCreationUnconfirmed) {
          await loadSpaces(rootPath);
          progress.fail(err.message);
          return;
        }
        console.error("clone_missing_space failed:", err);
        const branchMessage = gitBranchErrorMessage(err);
        if (branchMessage) {
          useGitStore.getState().setBranchError(spacePath, branchMessage);
          void loadSpaces(rootPath).catch((error) => {
            console.error("Failed to refresh partial materialization:", error);
          });
        }
        const message =
          branchMessage ??
          (typeof err === "string"
            ? err
            : ((err as Error)?.message ?? "error"));
        progress.fail(message);
        toast.error(m.git_clone_failed(), { description: message });
      } finally {
        progress.dispose();
      }
    },
    [loadSpaces, rootPath],
  );

  const handleRemoveBroken = useCallback(
    async (spaceId: string) => {
      if (!rootPath) return;

      try {
        await removeMissingSpace({ projectPath: rootPath, spaceId });
        await loadSpaces(rootPath);
      } catch (err) {
        if (err instanceof RuntimeOutcomeUnknownError)
          await loadSpaces(rootPath);
        console.error("remove_missing_space failed:", err);
        toast.error(remoteActionFailureMessage(err, m.toast_error()));
      }
    },
    [loadSpaces, rootPath],
  );

  return {
    handleCloneMissing,
    handleRemoveBroken,
  };
}
