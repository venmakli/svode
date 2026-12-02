import { useEffect, useState } from "react";
import {
  readProjectConnection,
  disconnectProjectConnection,
  retryProjectConnection,
  type ProjectConnectionStatus,
} from "@/platform/runtime/connection";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import { listenProjectConnection } from "@/platform/runtime/signals";

export function useProjectConnection(projectPath: string | null) {
  const [retrying, setRetrying] = useState(false);
  const [recovery, setRecovery] = useState<{
    savedCopy: string;
    recoveryCopySession: number;
  } | null>(null);
  const [snapshot, setSnapshot] = useState<{
    path: string;
    status: ProjectConnectionStatus | null;
  }>();

  useEffect(() => {
    if (!projectPath) return;
    let disposed = false;
    let received = false;
    let release: (() => void) | undefined;
    void (async () => {
      try {
        const stop = await listenProjectConnection((notice) => {
          if (disposed || notice.projectPath !== projectPath) return;
          received = true;
          setSnapshot({ path: projectPath, status: notice.status });
        });
        if (disposed) {
          stop();
          return;
        }
        release = stop;
        const status = await readProjectConnection(projectPath);
        if (!disposed && !received) setSnapshot({ path: projectPath, status });
      } catch {
        // A retired WebView cannot receive a new snapshot.
      }
    })();
    return () => {
      disposed = true;
      release?.();
    };
  }, [projectPath]);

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

  return {
    recovery: recovery?.savedCopy === projectPath ? recovery : null,
    recover,
    closeRecovery: () => setRecovery(null),
    status: snapshot?.path === projectPath ? snapshot.status : null,
    retrying,
    retry,
    disconnect,
  };
}
