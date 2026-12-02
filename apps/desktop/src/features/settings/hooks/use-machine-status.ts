import { useCallback, useEffect, useState } from "react";
import { getNativeErrorMessage } from "@/platform/native/errors";
import { listenProjectConnection } from "@/platform/runtime/signals";
import { readMachineStatus, type MachineReportDto } from "../api/machine-api";

export function useMachineStatus(
  machineId: string | undefined,
  catalogRevision: number,
) {
  const [revision, setRevision] = useState(0);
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
  useEffect(() => {
    if (!machineId) return;
    let canceled = false;
    let release: (() => void) | undefined;
    void listenProjectConnection((notice) => {
      if (!canceled && notice.status.machineId === machineId) refresh();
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
  }, [machineId, refresh]);
  return view?.key === key
    ? { report: view.report, error: view.error, pending: false, refresh }
    : { report: null, error: null, pending: true, refresh };
}
