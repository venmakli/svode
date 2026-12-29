import { useMemo } from "react";
import {
  isGitStatusConfirmed,
  useGitStore,
  useGitWatch,
  useRepositoryIds,
} from "@/features/git";
import {
  inspectionPaths,
  resolveInspectionScope,
  type ChangesTarget,
} from "../model/scope";
import {
  sessionArea,
  sessionWorkSpaces,
  sessionAreaPaths,
} from "../model/session-scope";

/**
 * The header and the open sheet both include every Space of the target,
 * even those that currently contribute no rows to the list.
 */
export function useSessionArea(target: ChangesTarget, visible = true) {
  const statuses = useGitStore((state) => state.statuses);
  const statusPending = useGitStore((state) => state.statusPending);
  const statusErrors = useGitStore((state) => state.statusErrors);
  const session = target.kind === "session" ? target : null;
  const spaces = sessionWorkSpaces(target);
  const repositories = useRepositoryIds(session ? spaces : []);
  useGitWatch(visible ? spaces : null, target.projectPath);
  const area = useMemo(
    () => (session ? sessionArea(session, statuses, repositories) : null),
    [session, statuses, repositories],
  );
  const { kind, sourceShape, spacePath, path } = target;
  const scope = useMemo(
    () => resolveInspectionScope({ kind, sourceShape, spacePath, path }),
    [kind, sourceShape, spacePath, path],
  );
  const snapshots = spaces.map((path) => ({
    spacePath: path,
    status: statuses[path],
    error: statusErrors[path],
    confirmed: isGitStatusConfirmed(
      { statuses, statusPending, statusErrors },
      path,
    ),
  }));
  const paths = area
    ? sessionAreaPaths(area)
    : inspectionPaths(scope, statuses[spacePath]);
  return {
    area,
    scope,
    snapshots,
    paths,
    confirmed: snapshots.every((snapshot) => snapshot.confirmed),
    incomplete: snapshots.some(({ status }) => status?.omittedFiles > 0),
  };
}

export type ChangesStatus = ReturnType<typeof useSessionArea>;
