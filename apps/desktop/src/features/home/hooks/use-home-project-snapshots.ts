import { useLayoutEffect, useMemo } from "react";
import {
  agentSessionForNavigationKey,
  isActiveAgentSession,
  useActiveProjectSessions,
  savedProjectSessionsSignature,
  type AgentSession,
} from "@/features/agent-sessions";
import {
  useNavigationState,
  type NavigationResolvedItem,
} from "@/features/navigation";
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

/** Observe the active project even when the Space sidebar replaces Home.
 * Only committed rows go into the window snapshot, never the temporary item. */
export function useActiveHomeProject(scope?: string, track = false) {
  const path = useSpace((state) => state.activeRootPath);
  const spaces = useSpace((state) => state.spaces);
  const navigation = useNavigationState((state) => state);
  const bound =
    !!path && navigation.projectPath === path && navigation.scope === scope;
  const previous = scope ? homeProjectSnapshot(scope) : undefined;
  const sessions = useActiveProjectSessions(
    bound ? path : null,
    previous?.sessions,
  );
  const denied = bound && (navigation.denied || sessions.denied);
  const loaded = bound && navigation.loaded;
  const display = denied ? undefined : loaded ? navigation : previous;
  const listed = sessions.sessions;
  useLayoutEffect(() => {
    if (!track || !scope || !bound) return;
    if (denied) rememberHomeProject(scope, null);
    else if (display && listed) {
      rememberHomeProject(scope, {
        pinned: display.pinned,
        kept: display.kept,
        sessions: listed,
        spaces: spaces.map(({ id, path, name }) => ({ id, path, name })),
      });
    }
  }, [track, scope, bound, denied, display, listed, spaces]);
  return {
    path,
    display,
    loaded,
    sessions,
    failed: (bound && navigation.failed) || sessions.failed || !!denied,
    retry: () => {
      if (!bound) return;
      void navigation.refresh();
      sessions.refresh();
    },
  };
}
