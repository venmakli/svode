import { useCallback, useEffect, useState } from "react";
import { getNativeErrorMessage } from "@/platform/native/errors";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  listenProjectConnection,
  listenScopedSignal,
} from "@/platform/runtime/signals";
import {
  connectLocalMachine,
  readMachineStatus,
  type MachineReportDto,
} from "../api/machine-api";

export function useMachineStatus(
  machineId: string | undefined,
  catalogRevision: number,
) {
  const [revision, setRevision] = useState(0);
  const [connecting, setConnecting] = useState(false);
  const [connectError, setConnectError] = useState<string | null>(null);
  const key = JSON.stringify([machineId, catalogRevision, revision]);
  const [view, setView] = useState<{
    key: string;
    report: MachineReportDto | null;
    error: string | null;
  } | null>(null);
  const refresh = useCallback(() => setRevision((value) => value + 1), []);
  useEffect(() => {
    let canceled = false;
    void readMachineStatus(machineId).then(
      (report) => {
        if (!canceled) setView({ key, report, error: null });
      },
      (error: unknown) => {
        if (!canceled)
          setView({ key, report: null, error: getNativeErrorMessage(error) });
      },
    );
    return () => {
      canceled = true;
    };
  }, [machineId, key]);
  const localClient = view?.report?.localClient === true;
  useEffect(() => {
    if (!machineId && !localClient) return;
    let canceled = false;
    let release: (() => void) | undefined;
    void listenProjectConnection((notice) => {
      if (
        !canceled &&
        (machineId
          ? notice.status.machineId === machineId
          : !isRemoteCopyKey(notice.projectPath))
      )
        refresh();
    })
      .then((stop) => {
        if (canceled) stop();
        else release = stop;
      })
      .catch(() => {});
    return () => {
      canceled = true;
      release?.();
    };
  }, [machineId, localClient, refresh]);
  // A Home-only client has no project connection event when its admitted
  // server goes away. The existing retained Home catalogue relay invalidates
  // on both attach and loss, so refresh the same join-only machine report.
  useEffect(() => {
    if (machineId || !localClient) return;
    let canceled = false;
    let release: (() => void) | undefined;
    void listenScopedSignal({ kind: "host" }, (signal) => {
      if (
        !canceled &&
        signal.name === "projects:changed" &&
        signal.copySession === undefined
      )
        refresh();
    })
      .then((stop) => {
        if (canceled) stop();
        else release = stop;
      })
      .catch(() => {});
    return () => {
      canceled = true;
      release?.();
    };
  }, [machineId, localClient, refresh]);
  const connect = async () => {
    if (machineId || connecting || !view?.report?.localClient) return;
    setConnectError(null);
    setConnecting(true);
    try {
      await connectLocalMachine();
    } catch (error) {
      setConnectError(getNativeErrorMessage(error));
    } finally {
      setConnecting(false);
      refresh();
    }
  };
  const localRecovery = { connect, connecting, connectError };
  return view?.key === key
    ? {
        report: view.report,
        error: view.error,
        pending: false,
        refresh,
        ...localRecovery,
      }
    : { report: null, error: null, pending: true, refresh, ...localRecovery };
}
