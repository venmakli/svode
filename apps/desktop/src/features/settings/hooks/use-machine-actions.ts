import { useRef, useState } from "react";
import { getNativeErrorMessage } from "@/platform/native/errors";
import {
  disconnectMachine,
  forgetMachine,
  stopLocalMachine,
  type LifecycleStatusDto,
} from "../api/machine-api";

/** Explicit client-only actions. A local unbind never calls the host. */
export function useSavedMachineActions(machineId: string, refresh: () => void) {
  const current = useRef(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  async function perform(action: "disconnect" | "forget") {
    if (current.current) return false;
    current.current = true;
    setPending(true);
    setError(null);
    try {
      if (action === "disconnect") await disconnectMachine(machineId);
      else await forgetMachine(machineId);
      refresh();
      return true;
    } catch (error) {
      setError(getNativeErrorMessage(error));
      return false;
    } finally {
      current.current = false;
      setPending(false);
    }
  }
  return { pending, error, perform };
}

export function useLocalMachineStop(
  initial: LifecycleStatusDto,
  refresh: () => void,
) {
  const current = useRef(false);
  const [status, setStatus] = useState(initial);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [changed, setChanged] = useState(false);
  const [requested, setRequested] = useState(false);
  async function confirm() {
    if (current.current || error || requested) return;
    current.current = true;
    setPending(true);
    try {
      const reply = await stopLocalMachine(
        status.instanceId,
        status.confirmation,
      );
      if (reply.outcome === "needs_confirmation") {
        setStatus(reply.status);
        setChanged(true);
      } else {
        setRequested(true);
      }
    } catch (error) {
      // Do not replay a possibly accepted stop. Close/check status first.
      setError(getNativeErrorMessage(error));
    } finally {
      current.current = false;
      setPending(false);
      refresh();
    }
  }
  return { status, pending, error, changed, requested, confirm };
}
