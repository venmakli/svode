// Native events remain only for the private local sign-in compatibility PTY.
import { useEffect } from "react";
import { onTerminalOutput } from "@/features/terminal/api/terminal";
import { publishTerminalOutput } from "@/features/terminal/lib/output-bus";

// Bounded managed-session/sign-in compatibility. Generic panel views now
// receive output, errors and exit exclusively through their attachment.
export function useTerminalEventBridge() {
  useEffect(() => {
    let cancelled = false;
    let release: (() => void) | undefined;
    void onTerminalOutput((event) => {
      publishTerminalOutput(event.ptyId, event.data);
    })
      .then((stop) => {
        if (cancelled) stop();
        else release = stop;
      })
      .catch((error) => {
        console.warn("Failed to listen to terminal output:", error);
      });
    return () => {
      cancelled = true;
      release?.();
    };
  }, []);
}
