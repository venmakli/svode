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
import { listenProjectConnection } from "@/platform/runtime/signals";

export function useProjectConnection(projectPath: string | null) {
  const copySession = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
    () => undefined,
  );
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
    try {
      await retryProjectConnection(projectPath);
    } catch {
      // The window relay owns connection status, including rejected retries.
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
    retrying,
    retry,
    disconnect,
  };
}
