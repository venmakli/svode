import { useEffect, useState, useSyncExternalStore } from "react";
import {
  readProjectConnection,
  disconnectProjectConnection,
  retryProjectConnection,
  type ProjectConnectionStatus,
} from "@/platform/runtime/connection";
import {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
import { localHomeError } from "@/platform/runtime/local-home-error";
import { listenProjectConnection } from "@/platform/runtime/signals";

export function useProjectConnection(projectPath: string | null) {
  const copySession = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
    () => undefined,
  );
  const [retryError, setRetryError] = useState<{
    path: string;
    message: string;
  } | null>(null);
  const [retrying, setRetrying] = useState(false);
  const [recovery, setRecovery] = useState<{
    savedCopy: string;
    recoveryCopySession: number;
  } | null>(null);
  const [snapshot, setSnapshot] = useState<{
    path: string;
    copySession: number | undefined;
    status: ProjectConnectionStatus | null;
    epoch: number;
  }>();

  useEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    let received = false;
    const current = () => !disposed && getActiveCopySession() === copySession;
    let release: (() => void) | undefined;
    const publish = (status: ProjectConnectionStatus | null) => {
      if (status?.phase === "connected" || status?.phase === "restarted")
        setRetryError(null);
      setSnapshot((previous) => {
        const same =
          previous?.path === projectPath &&
          previous.copySession === copySession;
        const before = same ? previous.status?.phase : undefined;
        const after = status?.phase;
        // If a disconnect and a reconnect arrive together, React may
        // render only the final online phase. The epoch still advances.
        const online = after === "connected" || after === "restarted";
        const epoch =
          (same ? previous.epoch : 0) + Number(online && before !== after);
        return { path: projectPath, copySession, status, epoch };
      });
    };
    void (async () => {
      try {
        const stop = await listenProjectConnection((notice) => {
          if (!current() || notice.projectPath !== projectPath) return;
          received = true;
          publish(notice.status);
        });
        if (!current()) {
          stop();
          return;
        }
        release = stop;
        const status = await readProjectConnection(projectPath);
        if (current() && !received) publish(status);
      } catch {
        // A settled failure is distinct from an unanswered initial read.
        if (current() && !received) publish(null);
      }
    })();
    return () => {
      disposed = true;
      release?.();
    };
  }, [projectPath, copySession]);

  async function retry() {
    if (!projectPath) return;
    setRetrying(true);
    setRetryError(null);
    try {
      await retryProjectConnection(projectPath);
    } catch (error) {
      // A failure before Home admission cannot be reported by the project relay.
      const home = localHomeError(error);
      if (home && getActiveCopySession() === copySession)
        setRetryError({ path: projectPath, message: home.message });
    } finally {
      setRetrying(false);
    }
  }

  async function disconnect() {
    if (!projectPath) return;
    setRetrying(true);
    try {
      await disconnectProjectConnection(projectPath);
    } finally {
      setRetrying(false);
    }
  }

  function recover() {
    const session = getActiveCopySession();
    if (session !== undefined && projectPath)
      setRecovery({ savedCopy: projectPath, recoveryCopySession: session });
  }

  const current =
    snapshot?.path === projectPath && snapshot.copySession === copySession
      ? snapshot
      : null;

  return {
    recovery:
      recovery?.savedCopy === projectPath &&
      recovery.recoveryCopySession === copySession
        ? recovery
        : null,
    recover,
    closeRecovery: () => setRecovery(null),
    status: current?.status ?? null,
    pending: Boolean(projectPath && !current),
    epoch: current?.epoch ?? 0,
    retryError: retryError?.path === projectPath ? retryError?.message : null,
    retrying,
    retry,
    disconnect,
  };
}
