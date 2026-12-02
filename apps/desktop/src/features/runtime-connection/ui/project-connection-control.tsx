import { useId, useRef, useState } from "react";
import { Server } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Popover,
  PopoverContent,
  PopoverDescription,
  PopoverHeader,
  PopoverTitle,
  PopoverTrigger,
} from "@/components/ui/popover";
import * as m from "@/paraglide/messages.js";
import type { ProjectConnectionPhase } from "@/platform/runtime/connection";
import { AddMachineDialog } from "@/features/settings";
import { useProjectConnection } from "../hooks/use-project-connection";

const labels: Record<ProjectConnectionPhase, () => string> = {
  connecting: m.runtime_connection_connecting,
  connected: m.runtime_connection_connected,
  reconnecting: m.runtime_connection_reconnecting,
  restarted: m.runtime_connection_restarted,
  rejected: m.runtime_connection_rejected,
  needsLogin: m.runtime_connection_needs_login,
  hostUnavailable: m.runtime_connection_host_unavailable,
  runtimeStopped: m.runtime_connection_runtime_stopped,
  machineChanged: m.runtime_connection_machine_changed,
  projectUnavailable: m.runtime_connection_missing_capability,
  missingCapability: m.runtime_connection_missing_capability,
  updateHost: m.runtime_connection_incompatible,
  updateClient: m.runtime_connection_incompatible,
};

const reasons: Partial<Record<ProjectConnectionPhase, () => string>> = {
  reconnecting: m.runtime_connection_reconnect_reason,
  rejected: m.runtime_connection_reject_reason,
  needsLogin: m.runtime_connection_login_reason,
  hostUnavailable: m.runtime_connection_host_reason,
  runtimeStopped: m.runtime_connection_stopped_reason,
  machineChanged: m.runtime_connection_machine_reason,
  projectUnavailable: m.runtime_connection_project_reason,
  missingCapability: m.project_open_runtime_missing_capabilities,
  updateHost: m.runtime_connection_update_host,
  updateClient: m.runtime_connection_update_client,
};

export function ProjectConnectionControl({
  projectPath,
}: {
  projectPath: string;
}) {
  const { status, retrying, retry, recovery, recover, closeRecovery } =
    useProjectConnection(projectPath);
  const [popoverOpen, setPopoverOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const titleId = useId();
  if (!status) return null;
  const { phase } = status;
  const machine = status.machineName ?? m.runtime_connection_remote_machine();
  const state = labels[phase]();
  const accessibleName = m.runtime_connection_label({ machine, state });
  const reason = reasons[phase]?.();
  const canRetry =
    phase === "reconnecting" ||
    phase === "hostUnavailable" ||
    phase === "machineChanged" ||
    phase === "rejected" ||
    phase === "missingCapability" ||
    phase === "updateHost" ||
    phase === "updateClient";
  const canRecover =
    phase === "needsLogin" ||
    phase === "runtimeStopped" ||
    phase === "projectUnavailable";

  return (
    <>
      <Popover open={popoverOpen} onOpenChange={setPopoverOpen}>
        <PopoverTrigger asChild>
          <Button
            ref={trigger}
            variant="ghost"
            size="sm"
            aria-label={accessibleName}
          >
            <Server data-icon="inline-start" />
            <span className="hidden max-w-32 truncate sm:inline">
              {machine}
            </span>
            {phase !== "connected" && <span>{state}</span>}
          </Button>
        </PopoverTrigger>
        <span className="sr-only" role="status">
          {accessibleName}
        </span>
        <PopoverContent align="end" side="bottom" aria-labelledby={titleId}>
          <PopoverHeader>
            <PopoverTitle id={titleId}>{machine}</PopoverTitle>
            <PopoverDescription>{reason ?? state}</PopoverDescription>
          </PopoverHeader>
          {status.diagnostic && (
            <p className="max-h-40 overflow-y-auto whitespace-pre-wrap wrap-break-word text-sm text-muted-foreground">
              {status.diagnostic}
            </p>
          )}
          {canRecover && (
            <Button
              size="sm"
              onClick={() => {
                setPopoverOpen(false);
                recover();
              }}
            >
              {m.runtime_connection_reconnect_action()}
            </Button>
          )}
          {canRetry && (
            <Button
              size="sm"
              variant="outline"
              disabled={retrying}
              onClick={retry}
            >
              {m.changes_retry()}
            </Button>
          )}
        </PopoverContent>
      </Popover>
      {recovery && (
        <AddMachineDialog
          open
          target={recovery}
          onOpenChange={(open) => {
            if (!open) closeRecovery();
          }}
          returnFocus={() => trigger.current?.focus()}
        />
      )}
    </>
  );
}
