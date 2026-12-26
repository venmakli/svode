import { useCallback, useState } from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  gitAuthChallengeFromRemoteUrl,
  isGitAuthRequiredError,
  type GitAuthChallenge,
  type GitCredentialTarget,
} from "@/features/git";
import { refreshRootCatalogueOnFailure } from "@/features/space";
import { useHomeProvisioning } from "./use-home-provisioning";
import { cloneRootProject } from "../api/root-project-actions";
import { getRootProjectErrorDescription } from "../lib/root-project-errors";
import { projectNameFromCloneUrl } from "@/features/project-provisioning";
import type { CloneProjectSubmit, CloningProject } from "../model/root-project";

interface UseCloneRootProjectInput {
  openProject: (id: string) => Promise<boolean | void>;
  setCloneDialogOpen: (open: boolean) => void;
}

interface PendingCloneProject {
  url: string;
  targetPath: string;
}

export function useCloneRootProject({
  openProject,
  setCloneDialogOpen,
}: UseCloneRootProjectInput) {
  const provision = useHomeProvisioning();
  const [cloningProject, setCloningProject] = useState<CloningProject | null>(
    null,
  );
  const [authChallenge, setAuthChallenge] = useState<GitAuthChallenge | null>(
    null,
  );
  const [authOpen, setAuthOpen] = useState(false);
  const [authSaving, setAuthSaving] = useState(false);
  const [authError, setAuthError] = useState<string | null>(null);
  const [pendingClone, setPendingClone] = useState<PendingCloneProject | null>(
    null,
  );

  const handleCloneProject = useCallback<CloneProjectSubmit>(
    async (url, targetPath) => {
      const name = projectNameFromCloneUrl(url);
      const clear = () =>
        setCloningProject((prev) => (prev?.path === targetPath ? null : prev));
      try {
        return await provision({
          kind: "clone",
          name,
          path: targetPath,
          start: () => {
            setCloneDialogOpen(false);
            setCloningProject({
              name,
              path: targetPath,
              phase: "Starting",
              percent: 0,
            });
            return refreshRootCatalogueOnFailure(
              () =>
                cloneRootProject(url, targetPath, (progress) => {
                  setCloningProject((prev) =>
                    prev?.path === targetPath
                      ? {
                          ...prev,
                          phase: progress.phase,
                          percent: progress.percent,
                        }
                      : prev,
                  );
                }),
              (error) => !isGitAuthRequiredError(error),
            );
          },
          settled: clear,
          open: openProject,
        });
      } catch (err) {
        if (isGitAuthRequiredError(err)) {
          clear();
          setPendingClone({ url, targetPath });
          setAuthChallenge(
            gitAuthChallengeFromRemoteUrl({
              remoteUrl: url,
              operation: "clone",
              detail:
                typeof err === "string"
                  ? err
                  : ((err as Error)?.message ?? null),
            }),
          );
          setAuthError(null);
          setAuthOpen(true);
          return false;
        }

        console.error("project_clone failed:", err);
        const message =
          typeof err === "string" ? err : ((err as Error)?.message ?? "error");
        setCloningProject((prev) =>
          prev?.path === targetPath
            ? { ...prev, phase: "Failed", percent: 0, error: message }
            : prev,
        );
        toast.error(m.git_clone_failed(), {
          description: getRootProjectErrorDescription(err),
        });
        window.setTimeout(() => {
          setCloningProject((prev) =>
            prev?.path === targetPath && prev.error === message ? null : prev,
          );
        }, 6000);
        return false;
      }
    },
    [openProject, setCloneDialogOpen, provision],
  );

  const setAuthDialogOpen = useCallback((open: boolean) => {
    setAuthOpen(open);
    if (!open) {
      setAuthError(null);
      setAuthChallenge(null);
      setPendingClone(null);
    }
  }, []);

  const saveAuthAndRetry = useCallback(async () => {
    if (!authChallenge?.remoteUrl || !pendingClone || authSaving) return;
    setAuthSaving(true);
    setAuthError(null);
    try {
      setAuthOpen(false);
      setAuthChallenge(null);
      setPendingClone(null);
      await handleCloneProject(pendingClone.url, pendingClone.targetPath);
    } catch {
      setAuthError(m.git_remote_auth_save_failed());
    } finally {
      setAuthSaving(false);
    }
  }, [authChallenge, authSaving, handleCloneProject, pendingClone]);

  const credentialTarget: GitCredentialTarget | null =
    pendingClone && authChallenge?.remoteUrl
      ? {
          kind: "root_clone",
          targetPath: pendingClone.targetPath,
          remoteUrl: authChallenge.remoteUrl,
        }
      : null;
  return {
    credentialTarget,
    authChallenge,
    authError,
    authOpen,
    authSaving,
    cloningProject,
    handleCloneProject,
    saveAuthAndRetry,
    setAuthDialogOpen,
  };
}
