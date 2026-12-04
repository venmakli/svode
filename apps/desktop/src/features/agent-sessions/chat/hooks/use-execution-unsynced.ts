import { useEffect, useState } from "react";
import { refreshGitStatus, useGitStore } from "@/features/git";
import { getSpaceSnapshot, useSpace } from "@/features/space";
import { getActiveCopySession } from "@/platform/runtime/copy-address";

/** Only confirmed status from the artifact copy can warn. Selection never
 * performs a sync, and independent child repositories count as well. */
export function useExecutionUnsynced(enabled: boolean): boolean {
  const root = useSpace((state) => state.activeRootPath);
  const spaces = useSpace((state) => state.spaces);
  const key = JSON.stringify([
    root,
    ...(spaces ?? [])
      .filter((space) => space.status === "ready")
      .map((space) => space.path),
  ]);
  const copy = getActiveCopySession();
  const [confirmed, setConfirmed] = useState<{
    key: string;
    copy: number | undefined;
    paths: string[];
  } | null>(null);
  const statuses = useGitStore((state) => state.statuses);
  const errors = useGitStore((state) => state.statusErrors);
  useEffect(() => {
    if (!enabled || !root) return;
    let current = true;
    const paths = (JSON.parse(key) as (string | null)[]).filter(
      (path): path is string => Boolean(path),
    );
    void Promise.allSettled(paths.map((path) => refreshGitStatus(path))).then(
      (results) => {
        if (
          current &&
          getSpaceSnapshot().activeRootPath === root &&
          getActiveCopySession() === copy
        )
          setConfirmed({
            key,
            copy,
            paths: paths.filter((_, i) => results[i]?.status === "fulfilled"),
          });
      },
    );
    return () => {
      current = false;
    };
  }, [enabled, root, key, copy]);
  return Boolean(
    enabled &&
    confirmed?.key === key &&
    confirmed.copy === copy &&
    confirmed.paths.some((path) => {
      const status = statuses[path];
      return (
        !errors[path] &&
        status &&
        (status.ahead > 0 ||
          status.hasStaged ||
          status.hasUnstaged ||
          status.totalFiles > 0)
      );
    }),
  );
}
