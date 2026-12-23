import { useId, useRef, useState, type ReactNode } from "react";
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
import { connectionLabel, connectionReason } from "../model/status-label";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { getNativeErrorMessage } from "@/platform/native/errors";
import { AddMachineDialog } from "@/features/settings";
import { useProjectConnection } from "../hooks/use-project-connection";

export function ProjectConnectionControl({
  projectPath,
  onOpenMachineSettings,
  copySelector,
}: {
  projectPath: string;
  onOpenMachineSettings?: (machineId?: string) => void;
  copySelector?: (close: () => void) => ReactNode;
}) {
  const {
    status,
    retryError,
    retrying,
    retry,
    disconnect,
    recovery,
    recover,
    closeRecovery,
  } = useProjectConnection(projectPath);
  const [popoverOpen, setPopoverOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const titleId = useId();
  const [actionError, setActionError] = useState<string | null>(null);
  // A lost or not-yet-read connection must not hide the deliberate switch
  // to a different linked copy.
  const local = !isRemoteCopyKey(projectPath);
  if (!status || (local && ["connected", "restarted"].includes(status.phase)))
    return copySelector ? copySelector(() => {}) : null;
  const { phase } = status;
  const machine =
    status.machineName ??
    (local
      ? m.settings_machines_this_computer()
      : m.runtime_connection_remote_machine());
  const state = connectionLabel(phase);
  const accessibleName = m.runtime_connection_label({ machine, state });
  const reason = connectionReason(phase);
  const canRetry =
    phase === "reconnecting" ||
    phase === "hostUnavailable" ||
    phase === "machineChanged" ||
    phase === "rejected" ||
    phase === "missingCapability" ||
    phase === "updateHost" ||
    phase === "updateClient" ||
    (local && (phase === "runtimeStopped" || phase === "projectUnavailable"));
  const canRecover =
    !local &&
    (phase === "needsLogin" ||
      phase === "runtimeStopped" ||
      phase === "projectUnavailable" ||
      phase === "disconnected");
  const canDisconnect =
    !local &&
    !["machineRemoved", "disconnected", "runtimeStopped", "stopping"].includes(
      phase,
    );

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
            <span className="max-w-16 truncate sm:max-w-32">{machine}</span>
            <span className="max-w-28 truncate">{state}</span>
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
          {copySelector?.(() => setPopoverOpen(false))}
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
          {retryError && (
            <p
              role="alert"
              className="text-sm text-destructive wrap-break-word"
            >
              {retryError}
            </p>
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
          {onOpenMachineSettings && (
            <Button
              size="sm"
              variant="outline"
              onClick={() => {
                setPopoverOpen(false);
                onOpenMachineSettings(local ? undefined : status.machineId);
              }}
            >
              {m.settings_machines_open_settings()}
            </Button>
          )}
          {canDisconnect && (
            <>
              <Button
                size="sm"
                variant="ghost"
                disabled={retrying}
                onClick={() => {
                  setActionError(null);
                  void disconnect().catch((error) =>
                    setActionError(getNativeErrorMessage(error)),
                  );
                }}
              >
                {m.settings_machines_disconnect()}
              </Button>
              {actionError && (
                <p role="alert" className="text-destructive text-sm">
                  {actionError}
                </p>
              )}
            </>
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
