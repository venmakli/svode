import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  useProjectCopies,
  groupForCopy,
  copyAddress,
  copyChoices,
} from "@/features/project-copies";
import { useSpace } from "@/features/space";
import {
  mergeLinkedCatalog,
  linkedCatalogSignature,
  readOwnLinkedSnapshot,
} from "../api/linked-catalog";
import { listSavedAgentSessions } from "../api";
import { activeAgentSessions, type AgentSession } from "../model";

export interface SavedProjectSessions {
  /** The listed sessions; null until the first read answers. */
  sessions: AgentSession[] | null;
  /** The active sessions in their Now order. */
  active: AgentSession[];
  /** The last read failed; the previous list stays shown. */
  failed: boolean;
  /** Reads the list again. */
  refresh: () => void;
}

/**
 * The sessions of a project other than the open one, read apart from the
 * project catalog: no agent connection starts and the project is not
 * repaired or written. Read once when mounted and on every `refresh`.
 */
export function useSavedProjectSessions(
  projectPath: string,
): SavedProjectSessions {
  const { catalog } = useProjectCopies();
  const roots = useSpace((state) => state.rootSpaces);
  const key = roots.find((root) => root.path === projectPath)?.id;
  const group = groupForCopy(catalog, key ?? null);
  const origin = catalog && key ? copyAddress(key, catalog) : null;
  const linked =
    group && origin && catalog && key
      ? {
          groupId: group.id,
          origin,
          admissions: group.admissions,
          choices: copyChoices(catalog, group, key, roots),
        }
      : undefined;
  const signature = linkedCatalogSignature(linked);
  const [snapshot, setSnapshot] = useState<{
    projectPath: string;
    signature: string;
    sessions: AgentSession[] | null;
    failed: boolean;
  } | null>(null);
  const currentSnapshot =
    snapshot?.projectPath === projectPath && snapshot.signature === signature
      ? snapshot
      : null;
  const sessions = currentSnapshot?.sessions ?? null;
  const failed = currentSnapshot?.failed ?? false;
  const request = useRef(0);

  const refresh = useCallback(() => {
    const current = ++request.current;
    const read = async () => {
      const base = listSavedAgentSessions(projectPath);
      return linked
        ? mergeLinkedCatalog(
            base.catch(() => readOwnLinkedSnapshot(linked, projectPath)),
            linked,
            true,
            false,
            () => current === request.current,
          )
        : base;
    };
    read().then(
      (result) => {
        if (current !== request.current) return;
        setSnapshot({
          projectPath,
          signature,
          sessions: result.sessions,
          failed: result.status === "partial",
        });
      },
      (error: unknown) => {
        if (current !== request.current) return;
        console.warn("agent_sessions_list_saved failed:", error);
        setSnapshot((previous) => ({
          projectPath,
          signature,
          sessions:
            previous?.projectPath === projectPath &&
            previous.signature === signature
              ? previous.sessions
              : null,
          failed: true,
        }));
      },
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projectPath, signature]);

  useEffect(() => {
    refresh();
    return () => {
      request.current += 1;
    };
  }, [refresh]);

  const active = useMemo(
    () => (sessions ? activeAgentSessions(sessions) : []),
    [sessions],
  );
  return { sessions, active, failed, refresh };
}
