import { useEffect, useMemo, useRef, useState } from "react";

import { listenAgentActorCatalogInvalidated } from "@/features/actors";
import {
  EMPTY_AGENT_ACTOR_OPTIONS,
  loadAgentActorOptions,
  type AgentActorOptionCatalog,
  type AgentActorOptionsState,
} from "@/features/actors/agent-reference";

export function useRoutineExecutors(
  projectPath: string,
  launchSpacePath: string,
) {
  const [request, setRequest] = useState(0);
  const ownerKey = JSON.stringify([projectPath, launchSpacePath]);
  const requestKey = JSON.stringify([projectPath, launchSpacePath, request]);
  const [snapshot, setSnapshot] = useState<{
    catalog: AgentActorOptionCatalog;
    error: string | null;
    loading: boolean;
    ownerKey: string;
    requestKey: string;
  }>({
    catalog: EMPTY_AGENT_ACTOR_OPTIONS,
    error: null,
    loading: true,
    ownerKey: "",
    requestKey: "",
  });

  const interest = useRef<Promise<void> | null>(null);
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    interest.current = listenAgentActorCatalogInvalidated(
      projectPath,
      launchSpacePath,
      () => {
        if (!disposed) setRequest((current) => current + 1);
      },
    ).then(
      (registeredUnlisten) => {
        if (disposed) registeredUnlisten();
        else unlisten = registeredUnlisten;
      },
      () => undefined,
    );
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [launchSpacePath, projectPath]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve(interest.current)
      .then(() => {
        if (cancelled) return;
        return loadAgentActorOptions(projectPath, launchSpacePath);
      })
      .then(
        (catalog) => {
          if (!cancelled && catalog) {
            setSnapshot({
              catalog,
              error: null,
              loading: false,
              ownerKey,
              requestKey,
            });
          }
        },
        (reason: unknown) => {
          if (cancelled) return;
          setSnapshot({
            catalog: EMPTY_AGENT_ACTOR_OPTIONS,
            error:
              reason instanceof Error && reason.message
                ? reason.message
                : String(reason),
            loading: false,
            ownerKey,
            requestKey,
          });
        },
      );
    return () => {
      cancelled = true;
    };
  }, [launchSpacePath, ownerKey, projectPath, requestKey]);

  const state = useMemo<AgentActorOptionsState>(() => {
    if (snapshot.requestKey === requestKey) {
      return {
        ...snapshot.catalog,
        error: snapshot.error,
        loading: snapshot.loading,
      };
    }
    return {
      ...(snapshot.ownerKey === ownerKey
        ? snapshot.catalog
        : EMPTY_AGENT_ACTOR_OPTIONS),
      error: null,
      loading: true,
    };
  }, [ownerKey, requestKey, snapshot]);

  return {
    retry: () => setRequest((current) => current + 1),
    state,
  };
}
