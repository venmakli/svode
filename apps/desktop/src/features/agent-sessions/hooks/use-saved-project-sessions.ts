import isEqual from "lodash/isEqual.js";
import { coalesceRefresh } from "@/shared/lib/coalesce-refresh";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  useProjectCopies,
  groupForCopy,
  copyAddress,
  copyChoices,
} from "@/features/project-copies";
import { savedProjectAccessDenied } from "@/platform/runtime/saved-project-error";
import type { ProjectCopiesCatalog } from "@/platform/project-copies/copies-api";
import { useSpace, type SpaceInfo } from "@/features/space";
import {
  mergeLinkedCatalog,
  unconfirmedLinkedRows,
  linkedCatalogSignature,
  readOwnLinkedSnapshot,
} from "../api/linked-catalog";
import { listSavedAgentSessions } from "../api";
import { activeAgentSessions, type AgentSession } from "../model";
import { useAgentSessionCatalog } from "./use-agent-session-catalog";

export interface SavedProjectSessions {
  /** The listed sessions; null until the first read answers. */
  sessions: AgentSession[] | null;
  /** The active sessions in their Now order. */
  active: AgentSession[];
  /** The last read failed; the previous list stays shown. */
  failed: boolean;
  denied?: boolean;
  /** Ready to update Now ordering and settle ended sessions. */
  current: boolean;
  /** Reads the list again. */
  refresh: () => void;
  invalidate?: () => void;
}

function linkedProject(
  catalog: ProjectCopiesCatalog | null,
  roots: SpaceInfo[],
  key: string | undefined,
) {
  const group = groupForCopy(catalog, key ?? null);
  const origin = catalog && key ? copyAddress(key, catalog) : null;
  return group && origin && catalog && key
    ? {
        groupId: group.id,
        origin,
        admissions: group.admissions,
        choices: copyChoices(catalog, group, key, roots),
      }
    : undefined;
}

export function savedProjectSessionsSignature(
  catalog: ProjectCopiesCatalog,
  roots: SpaceInfo[],
  key: string,
) {
  return linkedCatalogSignature(linkedProject(catalog, roots, key));
}

/** Linked copies already reconcile per-source evidence in mergeLinkedCatalog. */
function savedRows(
  result: Awaited<ReturnType<typeof listSavedAgentSessions>>,
  prior?: AgentSession[],
) {
  const rows = result.sessions.slice();
  if (result.status === "partial" || result.cache.mode === "stale-snapshot") {
    const listed = new Set(
      rows.flatMap((row) =>
        row.linked ? [] : [row.id, ...(row.aliasIds ?? [])],
      ),
    );
    for (const row of prior ?? []) {
      if (row.linked || listed.has(row.id)) continue;
      if (
        result.owner &&
        row.owner &&
        (result.owner.machineId !== row.owner.machineId ||
          result.owner.participantId !== row.owner.participantId)
      )
        continue;
      const reports = result.sources.filter(
        (report) => report.source === row.source,
      );
      if (
        result.cache.mode === "current" &&
        reports.length &&
        reports.every(
          (report) =>
            report.status === "ok" &&
            !report.diagnostics.some(
              ({ code }) =>
                code === "acp-list-truncated" || code === "acp-list-skipped",
            ),
        )
      )
        continue;
      rows.push({
        ...row,
        sourceUnavailable: true,
        sourceHadTerminal: Boolean(row.sourceHadTerminal || row.runtime?.ptyId),
        runtime: undefined,
      });
    }
  }
  return rows;
}

/**
 * The sessions of a project other than the open one, read apart from the
 * project catalog: no agent connection starts and the project is not
 * repaired or written. Read once when mounted and on every `refresh`.
 */
export function useSavedProjectSessions(
  projectPath: string,
  previous?: AgentSession[],
  onDenied?: () => void,
): SavedProjectSessions {
  const { catalog } = useProjectCopies();
  const roots = useSpace((state) => state.rootSpaces);
  const key = roots.find((root) => root.path === projectPath)?.id;
  const linked = linkedProject(catalog, roots, key);
  const signature = linkedCatalogSignature(linked);
  const [snapshot, setSnapshot] = useState<{
    projectPath: string;
    signature: string;
    sessions: AgentSession[] | null;
    failed: boolean;
    current: boolean;
  } | null>(null);
  const currentSnapshot =
    snapshot?.projectPath === projectPath && snapshot.signature === signature
      ? snapshot
      : null;
  const sessions = currentSnapshot?.sessions ?? previous ?? null;
  const last = useRef({ projectPath, signature, sessions: previous });

  const failed = currentSnapshot?.failed ?? false;
  const reads = useMemo(
    () =>
      coalesceRefresh(async (current) => {
        const prior =
          last.current.projectPath === projectPath &&
          last.current.signature === signature
            ? last.current.sessions
            : undefined;
        const read = async () => {
          const base = listSavedAgentSessions(projectPath);
          return linked
            ? mergeLinkedCatalog(
                base.catch((error: unknown) => {
                  if (savedProjectAccessDenied(error)) throw error;
                  return readOwnLinkedSnapshot(linked, projectPath);
                }),
                linked,
                true,
                false,
                current,
                undefined,
                prior ? { sessions: prior } : null,
              )
            : base;
        };
        await read().then(
          (result) => {
            if (!current()) return;
            const rows = savedRows(result, prior);
            last.current = { projectPath, signature, sessions: rows };
            const next = {
              projectPath,
              signature,
              sessions: rows,
              failed: result.status === "partial",
              current:
                result.status === "ok" && result.cache.mode === "current",
            };
            setSnapshot((previous) =>
              isEqual(previous, next) ? previous : next,
            );
          },
          (error: unknown) => {
            if (!current()) return;
            if (savedProjectAccessDenied(error)) onDenied?.();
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
              current: false,
            }));
          },
        );
      }),
    // The signature scopes the read to the exact linked sources and permissions.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [projectPath, signature, onDenied],
  );

  useEffect(() => {
    void reads.refresh();
    return reads.cancel;
  }, [reads]);

  const active = useMemo(
    () => (sessions ? activeAgentSessions(sessions) : []),
    [sessions],
  );
  return {
    sessions,
    active,
    failed,
    refresh: reads.refresh,
    invalidate: reads.invalidate,
    current: currentSnapshot?.current ?? false,
  };
}

/** Read only the current window's projection. A prior list never enters the
 * catalog and cannot confirm that a session ended or disappeared. */
export function useActiveProjectSessions(
  projectPath: string | null,
  previous?: AgentSession[],
): SavedProjectSessions {
  const result = useAgentSessionCatalog((state) =>
    state.projectPath === projectPath ? state.result : null,
  );
  const denied = useAgentSessionCatalog(
    (state) => state.projectPath === projectPath && !!state.accessDenied,
  );
  const error = useAgentSessionCatalog(
    (state) => state.projectPath === projectPath && !!state.error,
  );
  const sessions = useAgentSessionCatalog((state) =>
    state.projectPath === projectPath ? state.sessions : null,
  );
  const load = useAgentSessionCatalog((state) => state.load);
  const rows = useMemo(() => {
    if (result && sessions) {
      if (result.status === "ok" && result.cache.mode !== "stale-snapshot")
        return sessions;
      const live = { ...result, sessions };
      const rows = savedRows(live, previous);
      if (previous) rows.push(...unconfirmedLinkedRows(live, previous));
      return rows;
    }
    if (!previous) return null;
    // Linked capabilities belong to the live catalog, never a previous role.
    return previous.map((row) =>
      row.linked || error ? { ...row, sourceUnavailable: true } : row,
    );
  }, [result, sessions, previous, error]);
  return {
    denied,
    sessions: denied ? null : rows,
    active: !denied && rows ? activeAgentSessions(rows) : [],
    failed: error || result?.status === "partial",
    current:
      !!result &&
      !denied &&
      !error &&
      result.status === "ok" &&
      result.cache.mode !== "stale-snapshot",
    refresh: () => void load(),
  };
}
