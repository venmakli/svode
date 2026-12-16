import { useLayoutEffect, useMemo } from "react";
import {
  killTerminal,
  isHostedPrivateSignInTerminal,
} from "@/features/terminal/api/terminal";
import { clearTerminalOutput } from "@/features/terminal/lib/output-bus";
import type { TerminalTab } from "@/features/terminal/model/types";
import { cn } from "@/shared/lib/utils";
import { AddressedTerminalPane } from "./terminal-pane";
import {
  holdManagedOutput,
  retryPanelOutput,
  subscribeAddressedTerminalExit,
} from "../lib/panel-output";

interface PrivateSignInTerminalSurfaceProps {
  ptyId: string;
  title?: string;
  active?: boolean;
  /** Moves focus into the terminal once it is attached. */
  autoFocus?: boolean;
  className?: string;
  containerClassName?: string;
}

export function PrivateSignInTerminalSurface({
  ptyId,
  title = "Agent session",
  active = true,
  autoFocus = true,
  className,
  containerClassName,
}: PrivateSignInTerminalSurfaceProps) {
  return (
    <HostedSignInTerminalInstance
      key={ptyId}
      ptyId={ptyId}
      title={title}
      active={active}
      autoFocus={autoFocus}
      className={className}
      containerClassName={containerClassName}
    />
  );
}

export async function closePrivateSignInTerminalSurface(ptyId: string) {
  await killTerminal(ptyId);
  clearTerminalOutput(ptyId);
}

/** Calls the listener with the pty id of every hosted private sign-in terminal that exits. */
export function subscribePrivateSignInTerminalExit(
  listener: (ptyId: string) => void,
): () => void {
  return subscribeAddressedTerminalExit((id) => {
    if (isHostedPrivateSignInTerminal(id)) listener(id);
  });
}

/** Same positioned renderer as a project PTY, without a public tab or
 * takeover action. The private attempt's host owns its output and writer. */
function HostedSignInTerminalInstance({
  ptyId,
  title,
  active,
  autoFocus,
  className,
  containerClassName,
}: {
  ptyId: string;
  title: string;
  active: boolean;
  autoFocus: boolean;
  className?: string;
  containerClassName?: string;
}) {
  useLayoutEffect(() => holdManagedOutput(ptyId, true), [ptyId]);
  const tab = useMemo<TerminalTab>(
    () => ({
      id: ptyId,
      ptyId,
      title,
      cwd: "",
      scope: "project",
      scopeId: "agent-session",
      status: "ready",
      error: null,
      createdAt: "",
    }),
    [ptyId, title],
  );
  return (
    <div className={cn("relative h-full overflow-hidden", className)}>
      <AddressedTerminalPane
        tab={tab}
        active={active}
        panelOpen={active}
        autoFocus={autoFocus}
        containerClassName={containerClassName}
        onRetry={() => retryPanelOutput(ptyId)}
        onClose={() => closePrivateSignInTerminalSurface(ptyId)}
      />
    </div>
  );
}
