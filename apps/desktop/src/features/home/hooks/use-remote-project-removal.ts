import { useCallback, useState } from "react";
import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";

import type { SshActiveWorkDto } from "@/platform/ssh/inspection-api";

function readLiveWork(error: unknown): SshActiveWorkDto[] | null {
  if (
    error &&
    typeof error === "object" &&
    "kind" in error &&
    error.kind === "project_live_work" &&
    "work" in error &&
    Array.isArray(error.work)
  ) {
    return error.work as SshActiveWorkDto[];
  }
  return null;
}

/** Authentication and outcome verification are distinct from confirming
 * the destructive host action. A check never repeats the mutation. */
export function useRemoteProjectRemoval(
  onRemove: (deleteFiles: boolean, checkOnly?: boolean) => void | Promise<void>,
  onRemoved: () => void,
) {
  const [authenticating, setAuthenticating] = useState(false);
  const [pending, setPending] = useState(false);
  const [work, setWork] = useState<SshActiveWorkDto[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [unknown, setUnknown] = useState(false);

  const reset = useCallback(() => {
    setWork(null);
    setError(null);
    setUnknown(false);
    setAuthenticating(false);
    setPending(false);
  }, []);

  const ready = async (deleteFiles: boolean) => {
    setPending(true);
    try {
      await onRemove(deleteFiles, unknown);
      onRemoved();
      return true;
    } catch (issue) {
      const live = readLiveWork(issue);
      setWork(live);
      if (issue instanceof RuntimeOutcomeUnknownError) setUnknown(true);
      setError(
        live
          ? null
          : issue instanceof Error
            ? issue.message
            : issue &&
                typeof issue === "object" &&
                "message" in issue &&
                typeof issue.message === "string"
              ? issue.message
              : String(issue),
      );
      return false;
    } finally {
      setAuthenticating(false);
      setPending(false);
    }
  };

  return {
    authenticating,
    pending,
    work,
    error,
    unknown,
    reset,
    ready,
    authenticate: () => setAuthenticating(true),
    cancelAuthentication: () => setAuthenticating(false),
  };
}
