import * as m from "@/paraglide/messages.js";
import { listenScopedSignal } from "@/platform/runtime/signals";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  controlAppProcess,
  inspectAppManifest,
  listenAppManifestChanges,
  listenAppProcessChanges,
  listenAppVariablesChanged,
  revokeAppSource,
} from "../api/app-api";
import type {
  AppOwner,
  AppProcessControlAction,
  AppSession,
} from "../model/types";
import { isBlockedByVariables } from "../model/variables";

// `variablesOpen`: the Variables window of this App is open in its host.
export function useAppSession(owner: AppOwner, variablesOpen = false) {
  const { ownerPath, projectPath, spaceId, spacePath } = owner;
  const [requestKey, setRequestKey] = useState(0);
  const operationRef = useRef(0);
  const sessionKey = `${projectPath}\0${spaceId ?? ""}\0${spacePath}\0${ownerPath}`;
  const [result, setResult] = useState<{
    key: string;
    session: AppSession;
  }>(() => ({ key: sessionKey, session: { status: "loading" } }));
  const refresh = useCallback(
    (showLoading: boolean) => {
      if (showLoading) {
        setResult({ key: sessionKey, session: { status: "loading" } });
      }
      setRequestKey((key) => key + 1);
    },
    [sessionKey],
  );

  useEffect(() => {
    const currentOwner = { ownerPath, projectPath, spaceId, spacePath };
    const operation = ++operationRef.current;
    let cancelled = false;
    let capabilityToken: string | undefined;
    void inspectAppManifest(currentOwner)
      .then((inspection) => {
        if (cancelled || operation !== operationRef.current) {
          if (inspection.status === "ready" && inspection.capabilityToken) {
            void revokeAppSource(inspection.capabilityToken);
          }
          return;
        }
        if (inspection.status === "ready") {
          capabilityToken = inspection.capabilityToken;
          setResult({ key: sessionKey, session: inspection });
          return;
        }
        setResult({ key: sessionKey, session: inspection });
      })
      .catch((error: unknown) => {
        if (!cancelled && operation === operationRef.current) {
          const reason =
            error instanceof RemoteRuntimeActionError ||
            error instanceof RuntimeCapabilityUnavailableError
              ? error.message
              : undefined;
          setResult((current) => ({
            key: sessionKey,
            session:
              reason &&
              current.key === sessionKey &&
              current.session.status === "metadata"
                ? { ...current.session, refreshError: reason }
                : { status: "error", reason },
          }));
        }
      });

    return () => {
      cancelled = true;
      if (capabilityToken) void revokeAppSource(capabilityToken);
    };
  }, [ownerPath, projectPath, requestKey, sessionKey, spaceId, spacePath]);

  useEffect(() => {
    const currentOwner = { ownerPath, projectPath, spaceId, spacePath };
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenAppManifestChanges(currentOwner, () =>
      refresh(!isRemoteCopyKey(projectPath)),
    ).then((nextUnlisten) => {
      if (disposed) nextUnlisten();
      else unlisten = nextUnlisten;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [ownerPath, projectPath, refresh, spaceId, spacePath]);

  useEffect(() => {
    if (!isRemoteCopyKey(projectPath)) return;
    let closed = false;
    let unlisten: (() => void) | undefined;
    void listenScopedSignal(
      { kind: "project", project: projectPath },
      (signal) => {
        if (
          closed ||
          signal.name !== "runtime:connection" ||
          signal.payload.projectPath !== projectPath ||
          ["connected", "restarted"].includes(signal.payload.status.phase)
        )
          return;
        operationRef.current += 1;
        setResult((current) => {
          if (
            current.key !== sessionKey ||
            (current.session.status !== "loading" &&
              (current.session.status !== "ready" ||
                current.session.runtimeType !== "static"))
          )
            return current;
          return {
            key: sessionKey,
            session: {
              status: "error",
              reason: m.page_save_reason_disconnected(),
            },
          };
        });
      },
    ).then((stop) => {
      if (closed) stop();
      else unlisten = stop;
    });
    return () => {
      closed = true;
      unlisten?.();
    };
  }, [projectPath, sessionKey]);

  const session = useMemo<AppSession>(
    () => (result.key === sessionKey ? result.session : { status: "loading" }),
    [result, sessionKey],
  );

  // An agent may start, restart or stop the process in any state of the
  // surface, including stopped, failed and blocked by Variables: check the
  // App again without loading. Without an inspection yet the change may be
  // this App's.
  const ownerDirectory =
    "ownerDirectory" in session ? session.ownerDirectory : null;
  useEffect(() => {
    if (isRemoteCopyKey(projectPath)) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenAppProcessChanges(projectPath, (changed) => {
      if (ownerDirectory === null || changed === ownerDirectory) {
        refresh(false);
      }
    }).then((next) => {
      if (disposed) next();
      else unlisten = next;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [ownerDirectory, projectPath, refresh]);

  const blockedByVariables = isBlockedByVariables(session);
  // A fix may come without an event: on return to the window or after the
  // Variables window closes, check the blocked App again without loading.
  useEffect(() => {
    if (!blockedByVariables) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const recheck = () => {
      if (!disposed) refresh(false);
    };
    void listenAppVariablesChanged(recheck)
      .then((next) => {
        if (disposed) next();
        else {
          unlisten = next;
          recheck();
        }
      })
      .catch((error) => {
        if (!disposed)
          console.warn("Failed to subscribe to App variables:", error);
      });
    window.addEventListener("focus", recheck);
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener("focus", recheck);
    };
  }, [blockedByVariables, refresh]);

  const [variablesWereOpen, setVariablesWereOpen] = useState(variablesOpen);
  if (variablesWereOpen !== variablesOpen) {
    setVariablesWereOpen(variablesOpen);
    if (!variablesOpen && blockedByVariables) setRequestKey((key) => key + 1);
  }

  useEffect(() => {
    const delay =
      session.status === "launching"
        ? 250
        : session.status === "ready" && session.runtimeType === "process"
          ? 1_000
          : null;
    if (delay === null) return;
    const timer = window.setTimeout(() => refresh(false), delay);
    return () => window.clearTimeout(timer);
  }, [refresh, session]);

  const runProcessControl = useCallback(
    (action: AppProcessControlAction) => {
      const currentOwner = { ownerPath, projectPath, spaceId, spacePath };
      const operation = ++operationRef.current;
      setResult({ key: sessionKey, session: { status: "loading" } });
      void controlAppProcess(currentOwner, action)
        .then((inspection) => {
          if (operation === operationRef.current) {
            setResult({ key: sessionKey, session: inspection });
          }
        })
        .catch(() => {
          if (operation === operationRef.current) {
            setResult({ key: sessionKey, session: { status: "error" } });
          }
        });
    },
    [ownerPath, projectPath, sessionKey, spaceId, spacePath],
  );

  const retry = useCallback(() => {
    if (
      session.status === "unavailable" &&
      session.runtimeType === "process" &&
      !isBlockedByVariables(session)
    ) {
      runProcessControl("retry");
      return;
    }
    refresh(
      (session.status === "ready" && session.runtimeType === "static") ||
        !isRemoteCopyKey(projectPath),
    );
  }, [projectPath, refresh, runProcessControl, session]);

  return {
    rerunSetup: () => runProcessControl("rerun_setup"),
    restart: () => runProcessControl("restart"),
    retry,
    session,
    stop: () => runProcessControl("stop"),
  };
}
