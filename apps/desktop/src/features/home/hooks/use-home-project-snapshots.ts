import { useLayoutEffect, useMemo } from "react";
import {
  agentSessionForNavigationKey,
  isActiveAgentSession,
  savedProjectSessionsSignature,
  type AgentSession,
} from "@/features/agent-sessions";
import type { NavigationResolvedItem } from "@/features/navigation";
import { copyAddress, useProjectCopies } from "@/features/project-copies";
import { useSpace, type SpaceInfo } from "@/features/space";
import { homeProjectAvailability } from "../model/home-projects";

export interface HomeProjectSnapshot {
  pinned: NavigationResolvedItem[];
  kept: NavigationResolvedItem[];
  sessions: AgentSession[];
  spaces: Pick<SpaceInfo, "id" | "path" | "name">[];
}

// Window-local presentation only. No stores, subscriptions or pending actions.
const snapshots = new Map<string, HomeProjectSnapshot>();

export function homeProjectSnapshot(scope: string) {
  return snapshots.get(scope);
}

export function rememberHomeProject(
  scope: string,
  snapshot: HomeProjectSnapshot | null,
) {
  if (!snapshot) {
    snapshots.delete(scope);
    return;
  }
  const visible = new Set(snapshot.sessions.filter(isActiveAgentSession));
  for (const { key } of [...snapshot.pinned, ...snapshot.kept]) {
    if (key.kind !== "session" && key.kind !== "sessionLaunch") continue;
    const session = agentSessionForNavigationKey(key, snapshot.sessions);
    if (session) visible.add(session);
  }
  snapshots.set(scope, {
    ...snapshot,
    sessions: snapshot.sessions.filter((row) => visible.has(row)),
  });
}

/** Track registrations even while a project is collapsed or Home is away. */
export function useHomeProjectScopes() {
  const { catalog, error } = useProjectCopies();
  const roots = useSpace((state) => state.rootSpaces);
  const scopes = useMemo(() => {
    const keys = new Map<string, string>();
    if (!catalog || error) return keys;
    const otherWindows = new Set<string>();
    for (const root of roots) {
      if (homeProjectAvailability(root, otherWindows) !== "available") continue;
      const address = copyAddress(root.id, catalog);
      if (!address?.machineId || !address.projectId || !root.path) continue;
      keys.set(
        root.id,
        JSON.stringify([
          address.machineId,
          address.projectId,
          root.path,
          savedProjectSessionsSignature(catalog, roots, root.id),
        ]),
      );
    }
    return keys;
  }, [catalog, error, roots]);
  useLayoutEffect(() => {
    const valid = new Set(scopes.values());
    for (const key of snapshots.keys())
      if (!valid.has(key)) snapshots.delete(key);
  }, [scopes]);
  return scopes;
}
