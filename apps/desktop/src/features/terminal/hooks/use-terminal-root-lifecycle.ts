import { useEffect, useSyncExternalStore } from "react";
import {
  onTerminalProjectConnection,
  onTerminalRuntimeRefresh,
  getActiveCopySession,
  subscribeActiveCopySession,
} from "../api/terminal";
import { useSpace } from "@/features/space";
import { useTerminalStore } from "./use-terminal-store";

export function useTerminalRootLifecycle() {
  const projectPath = useSpace((state) => state.activeRootPath);
  const copySession = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
  );
  const switchProject = useTerminalStore((state) => state.switchProject);
  const refresh = useTerminalStore((state) => state.refreshProjectTerminals);
  useEffect(() => {
    void switchProject(projectPath);
    let disposed = false;
    const releases: Array<() => void> = [];
    const register = (promise: Promise<() => void>) => {
      void promise.then(
        (stop) => {
          if (disposed) stop();
          else releases.push(stop);
        },
        (error) =>
          console.warn("Terminal connection listener unavailable:", error),
      );
    };
    if (projectPath) {
      register(
        onTerminalProjectConnection(({ projectPath: changed, status }) => {
          if (
            !disposed &&
            changed === projectPath &&
            (status.phase === "connected" || status.phase === "restarted")
          )
            void refresh();
        }),
      );
      // The same byte-channel refresh is also emitted for a separate local
      // runtime, which has no external-machine connection badge.
      register(
        onTerminalRuntimeRefresh(projectPath, () => {
          if (!disposed) void refresh();
        }),
      );
    }
    return () => {
      disposed = true;
      releases.forEach((release) => release());
      void switchProject(null);
    };
  }, [projectPath, copySession, switchProject, refresh]);
}
