import type { LocalHomeConnectionError } from "@/platform/runtime/local-home-error";
import type { ReactNode } from "react";
import { useGitAvailability } from "../hooks/use-git-availability";
import { GitMissingDialog } from "./git-missing-dialog";

interface GitGateProps {
  blocked: ReactNode;
  renderConnectionFailure: (
    error: LocalHomeConnectionError,
    checking: boolean,
    retry: () => Promise<void>,
  ) => ReactNode;
  /**
   * The screens that need Git, mounted only once a supported Git is found.
   * `recheckGit` lets them hand a Git refusal back to this check.
   */
  children: (recheckGit: () => Promise<void>) => ReactNode;
}

/**
 * Git is checked before anything that needs it: a missing or too old Git
 * blocks the window with its dialog until "Check again" finds a supported one.
 */
export function GitGate({
  blocked,
  children,
  renderConnectionFailure,
}: GitGateProps) {
  const {
    available,
    availability,
    connectionError,
    checking,
    recheck,
    retryConnection,
  } = useGitAvailability();

  if (available === true) return children(recheck);

  return (
    <>
      {available === false && blocked}
      {connectionError ? (
        renderConnectionFailure(connectionError, checking, retryConnection)
      ) : (
        <GitMissingDialog
          open={available === false}
          availability={availability}
          onRecheck={recheck}
        />
      )}
    </>
  );
}
