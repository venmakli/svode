import { useCallback } from "react";
import { useHomeProvisioning } from "./use-home-provisioning";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { useSpace, useSpaceActions } from "@/features/space";
import { getRootProjectErrorDescription } from "../lib/root-project-errors";
import type { CreateProjectSubmit } from "../model/root-project";

interface UseCreateRootProjectInput {
  openProject: (id: string) => Promise<boolean | void>;
  setCreateDialogOpen: (open: boolean) => void;
}

export function useCreateRootProject({
  openProject,
  setCreateDialogOpen,
}: UseCreateRootProjectInput) {
  const provision = useHomeProvisioning();
  const { openRootFolder } = useSpace();
  const { createRoot } = useSpaceActions();

  return useCallback<CreateProjectSubmit>(
    async (name, icon, description, path) => {
      try {
        return await provision({
          kind: "create",
          name,
          path,
          start: () => createRoot(name, icon, description, path),
          open: (id) => {
            setCreateDialogOpen(false);
            return openProject(id);
          },
        });
      } catch (err) {
        const errStr = getRootProjectErrorDescription(err) ?? String(err);
        if (errStr.includes("Project already exists")) {
          toast.info(m.home_project_already_exists());
          setCreateDialogOpen(false);
          try {
            const project = await openRootFolder(path);
            await openProject(project.id);
          } catch (openErr) {
            console.error("Failed to open existing project:", openErr);
            toast.error(m.home_open_project_error(), {
              description: getRootProjectErrorDescription(openErr),
            });
          }
          return true;
        }

        console.error("Failed to create project:", err);
        toast.error(m.toast_error(), {
          description: getRootProjectErrorDescription(err),
        });
        return false;
      }
    },
    [createRoot, openProject, openRootFolder, setCreateDialogOpen, provision],
  );
}
