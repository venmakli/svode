import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";
import { useSpace } from "@/features/space";
import {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
import { observeAutoVersions } from "../api/git-auto-version-actions";
import { useGitStore } from "../model";

export function useAutoVersionWarning(
  projectPath: string | null,
  repository: string,
) {
  const projectId = useSpace((state) => state.activeRootId);
  const project = JSON.stringify([projectPath, projectId]);
  const session = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
    () => undefined,
  );
  const observer = useRef<ReturnType<typeof observeAutoVersions> | null>(null);
  useEffect(() => {
    if (!projectPath) return;
    const subscription = observeAutoVersions(projectPath, project);
    observer.current = subscription;
    return () => {
      subscription.dispose();
      observer.current = null;
    };
  }, [project, projectPath, session]);

  useEffect(() => {
    observer.current?.select(repository);
  }, [project, repository, session]);

  const warning = useGitStore((state) => state.autoVersion[repository]);
  const retry = useCallback(() => observer.current?.retry(), []);
  return { warning: warning?.project === project ? warning : null, retry };
}
