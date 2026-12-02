import { useEffect, useState } from "react";
import { listSavedMachines, type SshSavedMachine } from "../api/machine-api";

export function useSavedMachines() {
  const [machines, setMachines] = useState<SshSavedMachine[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [revision, setRevision] = useState(0);

  useEffect(() => {
    let disposed = false;
    void listSavedMachines().then(
      (saved) => {
        if (disposed) return;
        setMachines(saved);
        setError(null);
      },
      (cause) => {
        if (!disposed) setError(String(cause));
      },
    );
    return () => {
      disposed = true;
    };
  }, [revision]);

  return {
    machines,
    error,
    revision,
    refresh: () => setRevision((current) => current + 1),
  };
}
