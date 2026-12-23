import { useCallback, useEffect, useRef, useState } from "react";
import type {
  SettingsDestination,
  SettingsLeaveGuard,
} from "../model/settings-destination";

export function useSettingsNavigation(
  request: SettingsDestination,
  onClose: () => void,
) {
  const [destination, setDestination] = useState(request);
  const [pendingServer, setPendingServer] =
    useState<SettingsDestination | null>(null);
  const leaveGuard = useRef<SettingsLeaveGuard | null>(null);
  const lastRequest = useRef(request);
  const registerLeaveGuard = useCallback((guard: SettingsLeaveGuard) => {
    leaveGuard.current = guard;
    return () => {
      if (leaveGuard.current === guard) leaveGuard.current = null;
    };
  }, []);
  const navigate = useCallback((next: SettingsDestination) => {
    if (leaveGuard.current && !leaveGuard.current()) return;
    setPendingServer(null);
    setDestination(next);
  }, []);
  useEffect(() => {
    if (lastRequest.current === request) return;
    const transition = window.setTimeout(() => {
      lastRequest.current = request;
      // Some settings editors keep their unsaved form only while mounted.
      // An external request cannot silently discard it by switching sections.
      if (
        request.scope === "app" &&
        request.section === "machines" &&
        !request.machineId &&
        (destination.scope === "project" ||
          destination.section === "git-identity" ||
          destination.section === "providers" ||
          destination.section === "variables" ||
          leaveGuard.current?.() === false)
      ) {
        setPendingServer(request);
        return;
      }
      navigate(request);
    }, 0);
    return () => window.clearTimeout(transition);
  }, [request, destination, navigate]);
  const close = useCallback(() => {
    if (leaveGuard.current && !leaveGuard.current()) return;
    if (pendingServer) {
      setDestination(pendingServer);
      setPendingServer(null);
      return;
    }
    onClose();
  }, [onClose, pendingServer]);
  return { destination, navigate, close, registerLeaveGuard, pendingServer };
}
