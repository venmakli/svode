import { useCallback, useEffect, useRef, useState } from "react";
import { LocalHomeConnectionError } from "@/platform/runtime/local-home-error";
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
  connectionError: LocalHomeConnectionError | null;
  checking: boolean;
  recheck: () => Promise<void>;
  retryConnection: () => Promise<void>;
} {
  const [availability, setAvailability] = useState<GitAvailability | null>(
    null,
  );
  const [available, setAvailable] = useState<boolean | null>(null);
  const [connectionError, setConnectionError] =
    useState<LocalHomeConnectionError | null>(null);
  const [checking, setChecking] = useState(false);
  const inFlight = useRef(false);

  const check = useCallback(async (retry: boolean) => {
    if (inFlight.current) return;
    inFlight.current = true;
    setChecking(true);
    try {
      if (retry) await retryGitHostConnection();
      const status = await getGitAvailability();
      setAvailability(status);
      setAvailable(status.git && status.gitVersionSupported);
      setConnectionError(null);
    } catch (err) {
      setAvailability(null);
      setAvailable(false);
      setConnectionError(
        err instanceof LocalHomeConnectionError
          ? err
          : new LocalHomeConnectionError(
              err instanceof Error && err.message
                ? err.message
                : m.runtime_error_connection_unavailable(),
            ),
      );
    } finally {
      inFlight.current = false;
      setChecking(false);
    }
  }, []);
  const recheck = useCallback(() => check(false), [check]);
  const retryConnection = useCallback(() => check(true), [check]);

  useEffect(() => {
    void recheck();
  }, [recheck]);

  return {
    available,
    availability,
    connectionError,
    checking,
    recheck,
    retryConnection,
  };
}
