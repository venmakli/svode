import type { CloneProgressDto } from "@/platform/git/git-types";
import { useGitStore, type GitCloneProgress } from "../model";

export interface GitCloneProgressTracker {
  report: (progress: CloneProgressDto) => void;
  complete: () => void;
  fail: (message: string) => void;
  dispose: () => void;
}

function setSpaceCloneProgress(
  spacePath: string,
  progress: GitCloneProgress | null,
): void {
  useGitStore.getState().setCloning(spacePath, progress);
}

function toGitCloneProgress(progress: CloneProgressDto): GitCloneProgress {
  return {
    status: "progress",
    phase: progress.phase,
    percent: progress.percent,
  };
}

export function trackSpaceCloneProgress(
  spacePath: string,
): GitCloneProgressTracker {
  let disposed = false;
  setSpaceCloneProgress(spacePath, {
    status: "starting",
    phase: null,
    percent: 0,
  });

  return {
    report: (progress) => {
      if (!disposed)
        setSpaceCloneProgress(spacePath, toGitCloneProgress(progress));
    },
    complete: () => setSpaceCloneProgress(spacePath, null),
    fail: (message) => {
      const failure: GitCloneProgress = {
        status: "failed",
        phase: null,
        percent: 0,
        error: message,
      };
      setSpaceCloneProgress(spacePath, failure);
      window.setTimeout(() => {
        if (useGitStore.getState().cloning[spacePath] === failure) {
          setSpaceCloneProgress(spacePath, null);
        }
      }, 6000);
    },
    dispose: () => {
      disposed = true;
    },
  };
}
