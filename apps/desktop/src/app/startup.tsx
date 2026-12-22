import {
  createContext,
  useContext,
  useLayoutEffect,
  useReducer,
  useState,
  type ReactNode,
} from "react";
import { ProjectLoadingLogo } from "@/features/branding";

type Stage = "waiting" | "action" | "ready";
const ReportStage = createContext<(stage: Stage) => void>(() => {});

/** A blocking dialog can hand back to startup. The workspace never does. */
export function Startup({ children }: { children?: ReactNode }) {
  // The confirmed preference may change the native color scheme mid-check.
  const [dark] = useState(
    () => window.matchMedia?.("(prefers-color-scheme: dark)").matches,
  );
  const [stage, report] = useReducer(
    (current: Stage, next: Stage) => (current === "ready" ? current : next),
    "waiting",
  );
  return (
    <ReportStage.Provider value={report}>
      {stage === "waiting" && (
        <div className="svode-initial-loader" data-dark={dark || undefined}>
          <div data-tauri-drag-region="" />
          <ProjectLoadingLogo />
        </div>
      )}
      {children}
    </ReportStage.Provider>
  );
}

export function StartupTarget({ action = false }: { action?: boolean }) {
  const report = useContext(ReportStage);
  useLayoutEffect(() => {
    report(action ? "action" : "ready");
    if (action) return () => report("waiting");
  }, [action, report]);
  return null;
}
