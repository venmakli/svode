import { useMemo } from "react";
import { useGitStore, useGitWatch, useRepositoryIds } from "@/features/git";
import type { ChangesTarget } from "../model/scope";
import {
  sessionArea,
  sessionWorkSpaces,
  type SessionArea,
} from "../model/session-scope";

/**
 * The area of a session target over the current Git status and repository
 * of every Space its work touched; null for any other target. A visible
 * target observes its own Space even if it is not a session.
 */
export function useSessionArea(
  target: ChangesTarget,
  visible = true,
): SessionArea | null {
  const statuses = useGitStore((state) => state.statuses);
  const session = target.kind === "session" ? target : null;
  const spaces = session ? sessionWorkSpaces(session) : [];
  const repositories = useRepositoryIds(spaces);
  useGitWatch(
    visible ? (session ? spaces : target.spacePath) : null,
    target.projectPath,
  );
  return useMemo(
    () => (session ? sessionArea(session, statuses, repositories) : null),
    [session, statuses, repositories],
  );
}
