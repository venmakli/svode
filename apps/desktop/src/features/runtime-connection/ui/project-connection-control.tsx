import { useId } from "react";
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
import { useProjectConnection } from "../hooks/use-project-connection";

const labels: Record<ProjectConnectionPhase, () => string> = {
  connecting: m.runtime_connection_connecting,
  connected: m.runtime_connection_connected,
  reconnecting: m.runtime_connection_reconnecting,
  restarted: m.runtime_connection_restarted,
  rejected: m.runtime_connection_rejected,
  missingCapability: m.runtime_connection_missing_capability,
  updateHost: m.runtime_connection_incompatible,
  updateClient: m.runtime_connection_incompatible,
};

const reasons: Partial<Record<ProjectConnectionPhase, () => string>> = {
  reconnecting: m.runtime_connection_reconnect_reason,
  rejected: m.runtime_connection_reject_reason,
  missingCapability: m.project_open_runtime_missing_capabilities,
  updateHost: m.runtime_connection_update_host,
  updateClient: m.runtime_connection_update_client,
};

export function ProjectConnectionControl({
  projectPath,
}: {
  projectPath: string;
}) {
  const { status, retrying, retry } = useProjectConnection(projectPath);
  const titleId = useId();
  if (!status) return null;
  const { phase } = status;
  const machine = status.machineName ?? m.runtime_connection_remote_machine();
  const state = labels[phase]();
  const accessibleName = m.runtime_connection_label({ machine, state });
  const reason = reasons[phase]?.();
  const canRetry =
    phase === "reconnecting" ||
    phase === "rejected" ||
    phase === "missingCapability";

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button variant="ghost" size="sm" aria-label={accessibleName}>
          <Server data-icon="inline-start" />
          <span className="hidden max-w-32 truncate sm:inline">{machine}</span>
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
  );
}
