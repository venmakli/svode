import { useCallback } from "react";
import { useSpaceActions } from "@/features/space";
import { isRemoteProjectKey } from "../model/home-projects";

export function useDeleteRootProject() {
  const { deleteRoot } = useSpaceActions();

  return useCallback(
    async (id: string, deleteFiles: boolean, checkOnly?: boolean) => {
      try {
        await deleteRoot(id, deleteFiles, checkOnly);
      } catch (err) {
        if (isRemoteProjectKey(id)) throw err;
        console.error("Failed to delete project:", err);
      }
    },
    [deleteRoot],
  );
}
