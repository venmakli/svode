import { useEffect, useSyncExternalStore } from "react";
import { useSpace } from "@/features/space";
import {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
import { pathKey } from "@/shared/lib/local-paths";
import { retainGitStatus } from "../api/git-status-actions";

/** The tree, header, Peek and independent Changes windows share watches. */
export function useGitWatch(
  paths: string | readonly string[] | null,
  projectPath?: string | null,
) {
  const root = useSpace((state) => state.activeRootPath);
  const projectId = useSpace((state) => state.activeRootId);
  const degraded = useSpace((state) => state.activeRootDegradedRoute);
  const session = useSyncExternalStore(
    subscribeActiveCopySession,
    getActiveCopySession,
    () => undefined,
  );
  const project = projectPath ?? root;
  const key = JSON.stringify(
    typeof paths === "string" ? [paths] : (paths ?? []),
  );
  useEffect(() => {
    // Degraded config repair has its own one-file lease, no Space route.
    if (degraded) return;
    const releases = (JSON.parse(key) as string[]).map((path) => {
      const address = project ?? path;
      const owner = JSON.stringify([pathKey(address), projectId]);
      return retainGitStatus(address, path, owner);
    });
    return () => {
      for (const release of releases) release();
    };
  }, [degraded, key, project, projectId, session]);
}
