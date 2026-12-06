import * as m from "@/paraglide/messages.js";
import { getRootOpeningEpoch } from "@/features/space";
import { listenScopedSignal } from "@/platform/runtime/signals";
import {
  isHostOwnedProject,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import {
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  controlAppProcess,
  controlLocalAppView,
  inspectAppManifest,
  openLocalAppView,
  refreshLocalAppView,
  revokeLocalAppView,
  openLocalAppDirectory,
  openLocalAppBrowser,
  openAppOwnerDirectory,
  openAppUrlInBrowser,
  type AppViewRefresh,
  type LocalAppView,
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

type Opening = {
  key: string;
  promise: Promise<LocalAppView>;
  consumed: boolean;
  retired: boolean;
};

function retireOpening(opening: Opening | null): void {
  if (!opening || opening.retired) return;
  opening.retired = true;
  void opening.promise
    .then(
      ({ viewerToken }) => revokeLocalAppView(viewerToken),
      () => undefined,
    )
    .catch(() => undefined);
}

// `variablesOpen`: the Variables window of this App is open in its host.
export function useAppSession(owner: AppOwner, variablesOpen = false) {
  const { ownerPath, projectPath, spaceId, spacePath } = owner;
  const prepared =
    isHostOwnedProject(projectPath) && !isRemoteCopyKey(projectPath);
  const [request, setRequest] = useState<{
    revision: number;
    mode: AppViewRefresh;
  }>({ revision: 0, mode: "status" });
  const operationRef = useRef(0);
  const openingRef = useRef<Opening | null>(null);
  const lastOpening = useRef<{ ownerKey: string; sessionKey: string } | null>(
    null,
  );
  const controlRef = useRef<{
    key: string;
    operation: number;
    reconcile: boolean;
  } | null>(null);
  const ownerKey = `${projectPath}\0${spaceId ?? ""}\0${spacePath}\0${ownerPath}`;
  const sessionKey = prepared
    ? `${ownerKey}\0${getRootOpeningEpoch()}`
    : ownerKey;
  const [result, setResult] = useState<{
    key: string;
    session: AppSession;
  }>(() => ({ key: sessionKey, session: { status: "loading" } }));
  const refresh = useCallback(
    (showLoading: boolean, mode: AppViewRefresh = "status") => {
      // A signal emitted by this control can arrive before its terminal reply.
      // It cannot replace a Variables blocker (or cause a second launch).
      if (prepared && controlRef.current?.key === sessionKey) {
        if (mode === "reconcile") controlRef.current.reconcile = true;
        return;
      }
      if (showLoading) {
        setResult({ key: sessionKey, session: { status: "loading" } });
      }
      setRequest((current) => ({ revision: current.revision + 1, mode }));
    },
    [prepared, sessionKey],
  );

  // A viewer lease lives for the actual owner opening, independently of
  // poll/readback. Late opens are revoked, never stopped as processes.
  useEffect(
    () => () => {
      if (openingRef.current?.key === sessionKey) {
        retireOpening(openingRef.current);
        openingRef.current = null;
      }
      if (controlRef.current?.key === sessionKey) {
        controlRef.current = null;
        operationRef.current += 1;
      }
    },
    [prepared, sessionKey],
  );

  useEffect(() => {
    const currentOwner = { ownerPath, projectPath, spaceId, spacePath };
    const operation = ++operationRef.current;
    let cancelled = false;
    let capabilityToken: string | undefined;
    let slot: Opening | null = null;
    let load: Promise<import("../model/types").AppManifestInspection>;
    if (prepared) {
      const previous = openingRef.current;
      slot = previous;
      if (!slot || slot.key !== sessionKey || slot.retired) {
        retireOpening(slot);
        // Renew after a disconnect without automatic process start. A new
        // owner surface is the explicit opening intent.
        const explicitOpen =
          lastOpening.current?.ownerKey !== ownerKey ||
          // React StrictMode remounts the same effect/owner generation.
          // Its second open repeats the explicit mount, not a reconnect.
          (!previous && lastOpening.current?.sessionKey === sessionKey) ||
          (previous?.key === sessionKey &&
            previous.retired &&
            request.mode === "retry_opening");
        lastOpening.current = { ownerKey, sessionKey };
        slot = {
          key: sessionKey,
          promise: openLocalAppView(currentOwner, explicitOpen),
          consumed: false,
          retired: false,
        };
        openingRef.current = slot;
      }
      const exact = slot;
      load = exact.consumed
        ? exact.promise.then(({ viewerToken }) => {
            if (exact.retired) throw new Error("App viewer was retired");
            return refreshLocalAppView(viewerToken, request.mode);
          })
        : exact.promise.then(({ inspection }) => inspection);
    } else {
      load = inspectAppManifest(currentOwner);
    }
    void load
      .then((inspection) => {
        if (cancelled || operation !== operationRef.current) {
          if (
            !prepared &&
            inspection.status === "ready" &&
            inspection.capabilityToken
          ) {
            void revokeAppSource(inspection.capabilityToken);
          }
          return;
        }
        if (slot) slot.consumed = true;
        if (inspection.status === "ready") {
          if (!prepared) capabilityToken = inspection.capabilityToken;
          setResult({ key: sessionKey, session: inspection });
          return;
        }
        setResult((current) =>
          prepared &&
          request.mode === "status" &&
          inspection.status === "unavailable" &&
          inspection.runtimeType === "process" &&
          inspection.reason === "process_not_running" &&
          current.key === sessionKey &&
          isBlockedByVariables(current.session)
            ? current
            : { key: sessionKey, session: inspection },
        );
      })
      .catch((error: unknown) => {
        if (!cancelled && operation === operationRef.current) {
          if (prepared && slot === openingRef.current) retireOpening(slot);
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
  }, [
    ownerKey,
    ownerPath,
    prepared,
    projectPath,
    request,
    sessionKey,
    spaceId,
    spacePath,
  ]);

  useEffect(() => {
    const currentOwner = { ownerPath, projectPath, spaceId, spacePath };
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenAppManifestChanges(currentOwner, () =>
      refresh(!isRemoteCopyKey(projectPath), "reconcile"),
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
    if (!isHostOwnedProject(projectPath)) return;
    let closed = false;
    let unlisten: (() => void) | undefined;
    void listenScopedSignal(
      { kind: "project", project: projectPath },
      (signal) => {
        if (
          closed ||
          signal.name !== "runtime:connection" ||
          signal.payload.projectPath !== projectPath
        )
          return;
        const phase = signal.payload.status.phase;
        if (["connected", "restarted"].includes(phase)) {
          const slot = openingRef.current;
          if (prepared && slot?.key === sessionKey) {
            if (phase === "restarted" && !slot.retired) {
              operationRef.current += 1;
              if (controlRef.current?.key === sessionKey)
                controlRef.current = null;
              retireOpening(slot);
              setResult({ key: sessionKey, session: { status: "loading" } });
            }
            if (slot.retired) refresh(false, "status");
          }
          return;
        }
        operationRef.current += 1;
        if (controlRef.current?.key === sessionKey) controlRef.current = null;
        if (prepared && openingRef.current?.key === sessionKey)
          retireOpening(openingRef.current);
        setResult((current) => {
          if (
            current.key !== sessionKey ||
            (!prepared &&
              current.session.status !== "loading" &&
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
  }, [prepared, projectPath, refresh, sessionKey]);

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
      if (!disposed) refresh(false, "retry_opening");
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
    if (!variablesOpen && blockedByVariables)
      setRequest((current) => ({
        revision: current.revision + 1,
        mode: "retry_opening",
      }));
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
      if (prepared)
        controlRef.current = { key: sessionKey, operation, reconcile: false };
      setResult({ key: sessionKey, session: { status: "loading" } });
      const slot = openingRef.current;
      const command = prepared
        ? slot && slot.key === sessionKey && !slot.retired
          ? slot.promise.then(({ viewerToken }) => {
              if (slot.retired) throw new Error("App viewer was retired");
              return controlLocalAppView(viewerToken, action);
            })
          : Promise.reject(new Error("App viewer unavailable"))
        : controlAppProcess(currentOwner, action);
      void command
        .then((inspection) => {
          if (operation === operationRef.current) {
            setResult({ key: sessionKey, session: inspection });
          }
        })
        .catch(() => {
          if (operation === operationRef.current) {
            setResult({ key: sessionKey, session: { status: "error" } });
          }
        })
        .finally(() => {
          const control = controlRef.current;
          if (control?.operation !== operation) return;
          controlRef.current = null;
          if (operation === operationRef.current && control.reconcile)
            refresh(false, "reconcile");
        });
    },
    [ownerPath, prepared, projectPath, refresh, sessionKey, spaceId, spacePath],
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
      isBlockedByVariables(session) || (prepared && session.status === "error")
        ? "retry_opening"
        : "reconcile",
    );
  }, [prepared, projectPath, refresh, runProcessControl, session]);

  const nativeAction = (action: (token: string) => Promise<void>) => {
    const slot = openingRef.current;
    if (!slot || slot.key !== sessionKey || slot.retired) return;
    void slot.promise
      .then(({ viewerToken }) => {
        if (!slot.retired) return action(viewerToken);
      })
      .catch((error) => console.warn("App native action refused:", error));
  };

  return {
    prepared,
    rerunSetup: () => runProcessControl("rerun_setup"),
    restart: () => runProcessControl("restart"),
    retry,
    session,
    stop: () => runProcessControl("stop"),
    showFiles: () =>
      prepared
        ? nativeAction(openLocalAppDirectory)
        : void openAppOwnerDirectory(owner),
    openBrowser: (url: string) =>
      prepared
        ? nativeAction((token) => openLocalAppBrowser(token, url))
        : void openAppUrlInBrowser(url),
  };
}
