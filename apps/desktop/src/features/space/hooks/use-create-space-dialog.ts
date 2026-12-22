import {
  useCallback,
  useEffect,
  useState,
  useRef,
  type ChangeEvent,
  type FormEvent,
} from "react";
import { toast } from "sonner";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { RuntimeCreationUnconfirmed } from "@/features/runtime-connection/recovery";
import { RemoteRuntimeActionError } from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import {
  gitAuthChallengeFromRemoteUrl,
  isGitAuthRequiredError,
  type GitAuthChallenge,
  type GitCredentialTarget,
} from "@/features/git";
import { gitBranchErrorMessage } from "@/features/git";
import { useSpaceStore, type SpaceGitType } from "../model";
import {
  cloneAndRegisterSpace,
  type SpaceCloneProgress,
} from "../api/space-actions";
import {
  folderFromUrl,
  isCloneUrlValid,
  resolveFolderName,
  slugPreview,
  type CreateSpaceTab,
} from "../lib/space-folder-rules";
import { spaceCreationProblem } from "../api/space-creation";
import { useSpaceActions } from "./use-space-actions";
import { useSpacePathCollision } from "./use-space-path-collision";

interface UseCreateSpaceDialogInput {
  onOpenChange: (open: boolean) => void;
}

export function useCreateSpaceDialog({
  onOpenChange,
}: UseCreateSpaceDialogInput) {
  const { activeRootPath, activeRootName, loadSpaces } = useSpaceStore();
  const { createSpace } = useSpaceActions();

  const submitting = useRef(false);
  const [creating, setCreating] = useState(false);
  const [creationError, setCreationError] = useState<string | null>(null);
  const [tab, setTab] = useState<CreateSpaceTab>("create");
  const [name, setName] = useState("");
  const [icon, setIcon] = useState("\u{1F4C2}");
  const [url, setUrl] = useState("");
  const [folder, setFolder] = useState("");
  const [folderEdited, setFolderEdited] = useState(false);
  const [gitType, setGitType] = useState<SpaceGitType>("inline");
  const [cloneProgress, setCloneProgress] = useState<SpaceCloneProgress | null>(
    null,
  );
  const [cloneAuthChallenge, setCloneAuthChallenge] =
    useState<GitAuthChallenge | null>(null);
  const [cloneAuthOpen, setCloneAuthOpen] = useState(false);
  const [cloneAuthSaving, setCloneAuthSaving] = useState(false);
  const [cloneAuthError, setCloneAuthError] = useState<string | null>(null);
  const [pendingClone, setPendingClone] = useState<
    Parameters<typeof cloneAndRegisterSpace>[0] | null
  >(null);

  const resetForm = useCallback(() => {
    setCreationError(null);
    setTab("create");
    setName("");
    setIcon("\u{1F4C2}");
    setUrl("");
    setFolder("");
    setFolderEdited(false);
    setGitType("inline");
    setCloneProgress(null);
    setCloneAuthChallenge(null);
    setCloneAuthOpen(false);
    setCloneAuthError(null);
    setPendingClone(null);
  }, []);

  const autoFolder = tab === "create" ? slugPreview(name) : folderFromUrl(url);
  const folderInputValue = folderEdited ? folder : autoFolder;
  const resolvedFolder = resolveFolderName(folderInputValue);
  const effectiveFolder = resolvedFolder ?? "";
  const folderInvalid =
    folderEdited && folderInputValue.trim() !== "" && resolvedFolder === null;
  const targetPath =
    activeRootPath && effectiveFolder
      ? `${activeRootPath}/${effectiveFolder}`
      : null;
  const {
    checking: slugChecking,
    collision: slugCollision,
    error: slugError,
  } = useSpacePathCollision(activeRootPath, targetPath);
  const projectFolderName = isRemoteCopyKey(activeRootPath)
    ? (activeRootName ?? "")
    : activeRootPath
      ? (activeRootPath.split("/").pop() ?? "")
      : "";
  const trimmedUrl = url.trim();
  const urlValid = tab === "create" || isCloneUrlValid(trimmedUrl);
  const isCreateValid =
    tab === "create" &&
    name.trim() !== "" &&
    resolvedFolder !== null &&
    !slugChecking &&
    !slugCollision &&
    !slugError;
  const isCloneValid =
    tab === "clone" &&
    trimmedUrl !== "" &&
    urlValid &&
    resolvedFolder !== null &&
    !slugChecking &&
    !slugCollision &&
    !slugError;
  const isValid = isCreateValid || isCloneValid;
  const submitLabel =
    tab === "clone" ? m.git_clone_action() : m.project_create();

  useEffect(() => {
    setFolderEdited(false);
    setFolder("");
    setGitType(tab === "create" ? "inline" : "independent");
  }, [tab]);

  const handleFolderChange = useCallback(
    (event: ChangeEvent<HTMLInputElement>) => {
      if (submitting.current) return;
      setCreationError(null);
      setFolder(event.target.value);
      setFolderEdited(true);
    },
    [],
  );

  const runClone = useCallback(
    async (opts: {
      url: string;
      targetPath: string;
      parentPath: string;
      folderName: string;
      fallbackName: string;
      fallbackIcon: string;
      gitType: SpaceGitType;
    }) => {
      setCloneProgress({
        spacePath: opts.targetPath,
        phase: "Starting",
        percent: 0,
      });

      try {
        await cloneAndRegisterSpace(opts, (progress) => {
          setCloneProgress((current) =>
            current?.spacePath === opts.targetPath ? progress : current,
          );
        });
        await loadSpaces(opts.parentPath);
        onOpenChange(false);
        resetForm();
      } catch (err) {
        if (err instanceof RuntimeCreationUnconfirmed) {
          onOpenChange(false);
          resetForm();
          return;
        }
        if (isGitAuthRequiredError(err)) {
          setPendingClone(opts);
          setCloneAuthChallenge(
            gitAuthChallengeFromRemoteUrl({
              remoteUrl: opts.url,
              operation: "clone",
              detail:
                typeof err === "string"
                  ? err
                  : ((err as Error)?.message ?? null),
            }),
          );
          setCloneAuthError(null);
          setCloneAuthOpen(true);
          setCloneProgress(null);
          return;
        }

        console.error("git_clone_space failed:", err);
        toast.error(m.git_clone_failed(), {
          description:
            err instanceof RemoteRuntimeActionError
              ? err.message
              : (gitBranchErrorMessage(err) ?? undefined),
        });
        setCloneProgress(null);
      }
    },
    [loadSpaces, onOpenChange, resetForm],
  );

  const setCloneAuthDialogOpen = useCallback((open: boolean) => {
    setCloneAuthOpen(open);
    if (!open) {
      setCloneAuthError(null);
      setCloneAuthChallenge(null);
      setPendingClone(null);
    }
  }, []);

  const saveCloneAuthAndRetry = useCallback(async () => {
    if (!cloneAuthChallenge?.remoteUrl || !pendingClone || cloneAuthSaving) {
      return;
    }
    setCloneAuthSaving(true);
    setCloneAuthError(null);
    try {
      const retry = pendingClone;
      setCloneAuthOpen(false);
      setCloneAuthChallenge(null);
      setPendingClone(null);
      await runClone(retry);
    } catch {
      setCloneAuthError(m.git_remote_auth_save_failed());
    } finally {
      setCloneAuthSaving(false);
    }
  }, [cloneAuthChallenge, cloneAuthSaving, pendingClone, runClone]);

  const handleSubmit = useCallback(
    async (event: FormEvent) => {
      event.preventDefault();
      if (!activeRootPath || !isValid || submitting.current) return;

      if (tab === "create") {
        submitting.current = true;
        setCreating(true);
        setCreationError(null);
        try {
          await createSpace(
            activeRootPath,
            name.trim(),
            icon,
            effectiveFolder,
            gitType,
          );
          onOpenChange(false);
          resetForm();
        } catch (err) {
          if (err instanceof RuntimeCreationUnconfirmed) {
            onOpenChange(false);
            resetForm();
            return;
          }
          if (err instanceof RemoteRuntimeActionError) {
            toast.error(err.message);
          } else {
            setCreationError(spaceCreationProblem(err));
          }
        } finally {
          submitting.current = false;
          setCreating(false);
        }
        return;
      }

      if (!targetPath) return;
      void runClone({
        url: trimmedUrl,
        targetPath,
        parentPath: activeRootPath,
        folderName: effectiveFolder,
        fallbackName: effectiveFolder,
        fallbackIcon: "\u{1F4C2}",
        gitType,
      });
    },
    [
      activeRootPath,
      createSpace,
      effectiveFolder,
      gitType,
      icon,
      isValid,
      name,
      onOpenChange,
      resetForm,
      runClone,
      tab,
      targetPath,
      trimmedUrl,
    ],
  );

  const handleOpenChange = useCallback(
    (value: boolean) => {
      if (submitting.current) return;
      if (!value) resetForm();
      onOpenChange(value);
    },
    [onOpenChange, resetForm],
  );

  const cloneAuthTarget: GitCredentialTarget | null =
    pendingClone && cloneAuthChallenge?.remoteUrl
      ? {
          kind: "child_clone",
          projectPath: pendingClone.parentPath,
          targetPath: pendingClone.targetPath,
          gitType: pendingClone.gitType,
          remoteUrl: cloneAuthChallenge.remoteUrl,
        }
      : null;
  return {
    creating,
    creationError,
    cloneAuthChallenge,
    cloneAuthTarget,
    cloneAuthError,
    cloneAuthOpen,
    cloneAuthSaving,
    cloneProgress,
    effectiveFolder,
    folderInputValue,
    folderInvalid,
    gitType,
    handleFolderChange,
    handleOpenChange,
    handleSubmit,
    icon,
    isValid,
    name,
    projectFolderName,
    setGitType: (value: SpaceGitType) => {
      if (submitting.current) return;
      setCreationError(null);
      setGitType(value);
    },
    setIcon: (value: string) => {
      if (submitting.current) return;
      setCreationError(null);
      setIcon(value);
    },
    setName: (value: string) => {
      if (submitting.current) return;
      setCreationError(null);
      setName(value);
    },
    saveCloneAuthAndRetry,
    setCloneAuthDialogOpen,
    setTab: (value: CreateSpaceTab) => {
      if (submitting.current) return;
      setCreationError(null);
      setTab(value);
    },
    setUrl,
    slugCollision,
    slugError,
    submitLabel,
    tab,
    trimmedUrl,
    url,
    urlValid,
  };
}
