import { useEffect, useState } from "react";
import {
  listSavedMachines,
  type SshSavedMachine,
} from "@/platform/ssh/inspection-api";

export function useProjectMachines(open: boolean) {
  const [machines, setMachines] = useState<SshSavedMachine[]>([]);
  useEffect(() => {
    if (!open) return;
    let current = true;
    void listSavedMachines().then(
      (saved) => {
        if (current) setMachines(saved);
      },
      () => {
        if (current) setMachines([]);
      },
    );
    return () => {
      current = false;
    };
  }, [open]);
  return machines;
}
