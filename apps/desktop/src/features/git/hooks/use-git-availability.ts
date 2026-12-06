import { useCallback, useEffect, useState } from "react";
import type { GitAvailability } from "../model";
import {
  getGitAvailability,
  retryGitHostConnection,
} from "../api/git-availability-actions";
import * as m from "@/paraglide/messages.js";

/**
 * Check if a usable `git` is installed at startup. Returns:
 *  - `null` while the first check is running
 *  - `true`/`false` after the check resolves; a Git older than the minimum
 *    Svode supports is not usable; a failed host check is distinguished
 *    by `connectionError`, not a missing Git report.
 *
 * Exposes a stable `recheck` function so the missing-git dialog's
 * "Проверить снова" button can re-run detection. A recheck keeps the last
 * answer until the new one arrives. Connection recovery is explicit and
 * uses the existing local Home intent before the next read.
 */
export function useGitAvailability(): {
  available: boolean | null;
  availability: GitAvailability | null;
  connectionError: string | null;
  recheck: () => Promise<void>;
  retryConnection: () => Promise<void>;
} {
  const [availability, setAvailability] = useState<GitAvailability | null>(
    null,
  );
  const [available, setAvailable] = useState<boolean | null>(null);
  const [connectionError, setConnectionError] = useState<string | null>(null);

  const check = useCallback(async (retry: boolean) => {
    try {
      if (retry) await retryGitHostConnection();
      const status = await getGitAvailability();
      setAvailability(status);
      setAvailable(status.git && status.gitVersionSupported);
      setConnectionError(null);
    } catch (err) {
      console.error("git_check_availability failed:", err);
      setAvailability(null);
      setAvailable(false);
      setConnectionError(
        err instanceof Error && err.message
          ? err.message
          : m.runtime_error_connection_unavailable(),
      );
    }
  }, []);
  const recheck = useCallback(() => check(false), [check]);
  const retryConnection = useCallback(() => check(true), [check]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- async setState after await
    void recheck();
  }, [recheck]);

  return { available, availability, connectionError, recheck, retryConnection };
}
