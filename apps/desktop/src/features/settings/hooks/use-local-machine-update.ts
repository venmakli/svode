import { useEffect, useRef, useState } from "react";
import { localMachineUpdate, type LocalUpdateResult } from "../api/machine-api";

export function useLocalMachineUpdate(onUpdated: () => void) {
  const [inventory, setInventory] = useState<LocalUpdateResult | null>(null);
  const [changed, setChanged] = useState(false);
  const [failed, setFailed] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const submitting = useRef(false);

  useEffect(() => {
    let current = true;
    void localMachineUpdate().then(
      (report) => {
        if (current) setInventory(report);
      },
      () => {
        if (current) setFailed(true);
      },
    );
    return () => {
      current = false;
    };
  }, []);

  async function confirm() {
    if (submitting.current || inventory?.outcome !== "waiting" || failed)
      return;
    submitting.current = true;
    setConfirming(true);
    try {
      const result = await localMachineUpdate(inventory.updateConfirmation);
      setInventory(result);
      if (result.outcome === "waiting") setChanged(true);
      if (result.outcome === "updating") onUpdated();
    } catch {
      // A lost answer is not permission to submit this decision twice.
      setFailed(true);
    } finally {
      submitting.current = false;
      setConfirming(false);
    }
  }

  return { inventory, changed, failed, confirming, confirm };
}
