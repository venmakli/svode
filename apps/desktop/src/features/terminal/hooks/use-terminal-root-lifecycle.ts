import { useEffect } from "react";
import { useSpace } from "@/features/space";
import { useTerminalStore } from "./use-terminal-store";

export function useTerminalRootLifecycle() {
  const projectPath = useSpace((state) => state.activeRootPath);
  const switchProject = useTerminalStore((state) => state.switchProject);
  useEffect(() => {
    void switchProject(projectPath);
    return () => {
      void switchProject(null);
    };
  }, [projectPath, switchProject]);
}
