import { useCallback } from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  confirmLinkedCopy,
  CopySelector,
  copyChoices,
  groupForCopy,
  useProjectCopies,
} from "@/features/project-copies";
import { useSpace } from "@/features/space";
import { useRootProjectNavigation } from "@/features/home";
import { ProjectConnectionControl } from "@/features/runtime-connection";
import { AddMachineDialog } from "@/features/settings";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { passNavigationGuards } from "./navigation-guards";
import { useShellStore } from "./model";

export function ProjectCopyHeader() {
  const { catalog } = useProjectCopies();
  const activeRootId = useSpace((state) => state.activeRootId);
  const activeRootPath = useSpace((state) => state.activeRootPath);
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const opened = useCallback(
    () => useShellStore.getState().openContentSurface(),
    [],
  );
  const validateLinkedCopy = useCallback(
    async (groupId: string, origin: string, target: string) => {
      try {
        if (await confirmLinkedCopy(groupId, origin, target)) return true;
      } catch {
        /* An unavailable catalog cannot authorize a stale switch. */
      }
      toast.error(m.project_copies_changed());
      return false;
    },
    [],
  );
  const navigation = useRootProjectNavigation({
    beforeRootOpen: passNavigationGuards,
    onRootOpened: opened,
    validateLinkedCopy,
  });
  if (!activeRootId || !activeRootPath) return null;
  const group = groupForCopy(catalog, activeRootId);
  const choices =
    catalog && group
      ? copyChoices(catalog, group, activeRootId, rootSpaces)
      : [];
  const select = (key: string) => {
    if (group && choices.some((choice) => choice.key === key))
      void navigation.switchCopyInCurrentWindow(key, group.id, activeRootId);
  };
  return (
    <>
      {isRemoteCopyKey(activeRootPath) ? (
        <ProjectConnectionControl
          key={activeRootPath}
          projectPath={activeRootPath}
          onOpenMachineSettings={(machineId) =>
            useShellStore.getState().openAppSettings("machines", machineId)
          }
          copySelector={
            choices.length > 1
              ? (close) => (
                  <CopySelector
                    choices={choices}
                    selected={activeRootId}
                    onSelect={(key) => {
                      close();
                      select(key);
                    }}
                  />
                )
              : undefined
          }
        />
      ) : choices.length > 1 ? (
        <CopySelector
          choices={choices}
          selected={activeRootId}
          onSelect={select}
          compact
        />
      ) : null}
      {navigation.linkedCopy && (
        <AddMachineDialog
          key={navigation.linkedCopy}
          open
          target={{ savedCopy: navigation.linkedCopy }}
          onOpenChange={(open) => {
            if (!open) navigation.closeLinkedCopy();
          }}
          onProjectReady={navigation.openPreparedLinkedCopy}
        />
      )}
    </>
  );
}
