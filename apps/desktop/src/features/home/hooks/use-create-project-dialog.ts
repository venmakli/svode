import { leaveProjectCreation, useProjectCheck } from "./use-home-provisioning";
import { useCallback, useState, type FormEvent } from "react";
import { pickRootProjectFolder } from "../api/root-project-actions";
import type { CreateProjectSubmit } from "../model/root-project";

interface UseCreateProjectDialogInput {
  onOpenChange: (open: boolean) => void;
  onSubmit: CreateProjectSubmit;
}

export function useCreateProjectDialog({
  onOpenChange,
  onSubmit,
}: UseCreateProjectDialogInput) {
  const [name, setName] = useState("");
  const [icon, setIcon] = useState("\u{1F4C1}");
  const [description, setDescription] = useState("");
  const [folderPath, setFolderPath] = useState("");

  const resetForm = useCallback(() => {
    setName("");
    setIcon("\u{1F4C1}");
    setDescription("");
    setFolderPath("");
  }, []);

  const pending = useProjectCheck(folderPath);
  const handleSubmit = useCallback(
    (event: FormEvent) => {
      event.preventDefault();
      if (pending) {
        void pending.check?.();
        return;
      }
      if (!name.trim() || !folderPath.trim()) return;

      void Promise.resolve(
        onSubmit(
          name.trim(),
          icon,
          description.trim() || undefined,
          folderPath.trim(),
        ),
      ).then((confirmed) => {
        if (confirmed !== false) resetForm();
      });
    },
    [description, folderPath, icon, name, onSubmit, pending, resetForm],
  );

  const handleOpenChange = useCallback(
    (value: boolean) => {
      if (!value) {
        leaveProjectCreation();
        if (!pending) resetForm();
      }
      onOpenChange(value);
    },
    [onOpenChange, pending, resetForm],
  );

  const handleBrowseFolder = useCallback(async () => {
    const selected = await pickRootProjectFolder();
    if (selected) {
      setFolderPath(selected);
    }
  }, []);

  return {
    description,
    folderPath,
    handleBrowseFolder,
    handleOpenChange,
    handleSubmit,
    pending,
    icon,
    isValid: name.trim() !== "" && folderPath.trim() !== "",
    name,
    setDescription,
    setFolderPath,
    setIcon,
    setName,
  };
}
