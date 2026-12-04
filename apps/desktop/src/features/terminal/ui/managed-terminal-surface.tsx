import { useLayoutEffect, useMemo } from "react";
import { cn } from "@/shared/lib/utils";
import { killTerminal, spawnManagedTerminal } from "../api/terminal";
import {
  holdManagedOutput,
  retryPanelOutput,
  takePanelControl,
} from "../lib/panel-output";
import { clearTerminalOutput } from "../lib/output-bus";
import type { TerminalTab } from "../model/types";
import { AddressedTerminalPane } from "./terminal-pane";

interface ManagedTerminalSurfaceProps {
  ptyId: string;
  projectPath: string;
  title?: string;
  active?: boolean;
  autoFocus?: boolean;
  className?: string;
  containerClassName?: string;
}

export async function closeManagedTerminalSurface(ptyId: string) {
  await killTerminal(ptyId);
  clearTerminalOutput(ptyId);
}

export function spawnManagedTerminalSurface(
  spacePath: string,
  projectPath: string,
  title: string,
  attemptId: string,
) {
  return spawnManagedTerminal(
    spacePath,
    120,
    30,
    projectPath,
    title,
    attemptId,
  );
}

export function ManagedTerminalSurface(props: ManagedTerminalSurfaceProps) {
  return (
    <ManagedTerminalInstance
      key={`${props.projectPath}:${props.ptyId}`}
      {...props}
    />
  );
}

function ManagedTerminalInstance({
  ptyId,
  title = "Agent session",
  active = true,
  autoFocus = true,
  className,
  containerClassName,
}: ManagedTerminalSurfaceProps) {
  useLayoutEffect(() => holdManagedOutput(ptyId), [ptyId]);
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
        onClose={() => closeManagedTerminalSurface(ptyId)}
        onTakeover={() => takePanelControl(ptyId)}
      />
    </div>
  );
}
