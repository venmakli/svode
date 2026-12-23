import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Monitor, Server } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { connectionLabel } from "@/features/runtime-connection/connection";
import { MachineProfileSection } from "./participant-profile";
import { useMachineProfile } from "../hooks/use-machine-profile";
import { useMachineStatus } from "../hooks/use-machine-status";
import { useSavedMachineActions } from "../hooks/use-machine-actions";
import type { SettingsLeaveGuard } from "../model/settings-destination";
import {
  machineModeSummary,
  serverIndicatorHint,
} from "../model/machine-facts";
import type {
  LifecycleStatusDto,
  MachineIntent,
  SshSavedMachine,
} from "../api/machine-api";
import {
  SettingsGroup,
  SettingsOwnerBlock,
  SettingsRow,
  SettingsRowSkeleton,
} from "./settings-layout";
import { MachineWorkFacts } from "./machine-work-facts";
import { LocalMachineUpdate } from "./local-machine-update-dialog";
import { LocalMachineStopDialog } from "./local-machine-stop-dialog";

export function MachineBlock({
  machine,
  focused,
  focusProfile,
  registerProfileGuard,
  catalogRevision,
  onConnect,
  onEditAddress,
  onManage,
  onInspectUpdate,
  onRefreshCatalog,
}: {
  machine: SshSavedMachine | null;
  focused?: object;
  focusProfile?: boolean;
  registerProfileGuard?: (guard: SettingsLeaveGuard) => () => void;
  catalogRevision: number;
  onConnect: (machine: SshSavedMachine) => void;
  onEditAddress: (machine: SshSavedMachine) => void;
  onManage: (machine: SshSavedMachine, intent: MachineIntent) => void;
  onInspectUpdate: (machine: SshSavedMachine) => void;
  onRefreshCatalog: () => void;
}) {
  const [open, setOpen] = useState(!machine || !!focused);
  const [lastFocus, setLastFocus] = useState(focused);
  if (lastFocus !== focused) {
    setLastFocus(focused);
    if (focused) setOpen(true);
  }
  const heading = useRef<HTMLElement | null>(null);
  const status = useMachineStatus(machine?.machine.id, catalogRevision);
  const { report, pending, error, refresh, connect, connecting, connectError } =
    status;
  const profile = useMachineProfile(
    machine?.machine.id ?? "",
    Boolean(machine && open),
    `${catalogRevision}:${report?.phase ?? "checking"}`,
  );
  useLayoutEffect(
    () => registerProfileGuard?.(() => !profile.saving),
    [registerProfileGuard, profile.saving],
  );
  const [localStop, setLocalStop] = useState<LifecycleStatusDto | null>(null);
  useEffect(() => {
    if (focused && !focusProfile) {
      heading.current?.scrollIntoView?.({ block: "nearest" });
      heading.current?.focus();
    }
  }, [focused, focusProfile]);
  const title = machine?.machine.name ?? m.settings_machines_this_computer();
  const phase = pending
    ? m.settings_machines_checking_status()
    : report
      ? report.phase === "connected" &&
        (machine || report.localClient) &&
        !report.connected
        ? m.settings_machines_available()
        : connectionLabel(report.phase)
      : m.settings_machines_unknown();
  const localUpdate =
    !machine &&
    report?.localClient &&
    report.installation?.state === "installed"
      ? report.installation.pending
      : null;
  const desktop =
    report?.installation?.state === "installed" &&
    report.installation.active.kind === "desktop";
  return (
    <SettingsOwnerBlock
      title={title}
      icon={
        machine ? <Server className="size-4" /> : <Monitor className="size-4" />
      }
      badges={
        <Badge variant="secondary">
          <span role="status">{phase}</span>
        </Badge>
      }
      summary={report ? machineModeSummary(report) : undefined}
      collapsible={{
        open,
        onOpenChange: (next) => {
          if (!profile.saving) setOpen(next);
        },
      }}
      headingRef={(node) => {
        heading.current = node;
      }}
    >
      <SettingsGroup title={m.settings_machines_work()}>
        {pending ? (
          <SettingsRowSkeleton />
        ) : report ? (
          <div className="px-4 py-3">
            <MachineWorkFacts report={report} />
          </div>
        ) : (
          <SettingsRow
            label={m.settings_machines_status_unavailable()}
            error={error}
          >
            <Button variant="outline" onClick={refresh}>
              {m.app_retry()}
            </Button>
          </SettingsRow>
        )}
        {localUpdate &&
          !localUpdate.error &&
          !localUpdate.restarting &&
          !localUpdate.confirmationQueued && (
            <SettingsRow label={m.settings_machines_update_action()}>
              <LocalMachineUpdate
                key={localUpdate.id}
                onUpdated={() => void connect()}
              />
            </SettingsRow>
          )}
        <SettingsRow
          label={m.settings_machines_status()}
          description={
            !machine && report
              ? serverIndicatorHint(report, navigator.platform)
              : undefined
          }
        >
          {machine ? (
            <Button
              variant="outline"
              size="sm"
              disabled={pending}
              onClick={() => onManage(machine, "status")}
            >
              {m.settings_machines_check_status()}
            </Button>
          ) : (
            <Button
              variant="outline"
              size="sm"
              disabled={pending}
              onClick={refresh}
            >
              {m.settings_machines_check_status()}
            </Button>
          )}
        </SettingsRow>
        {machine &&
          (!desktop ||
            report?.phase === "updateHost" ||
            (report?.installation?.state === "installed" &&
              report.installation.pending)) && (
            <SettingsRow
              label={m.settings_machines_update_action()}
              description={
                desktop
                  ? m.settings_machines_update_desktop()
                  : m.settings_machines_update_inspection_note()
              }
            >
              {!desktop && (
                <Button
                  variant="outline"
                  size="sm"
                  disabled={pending || report?.phase === "machineChanged"}
                  onClick={() => onInspectUpdate(machine)}
                >
                  {m.settings_machines_update_inspection()}
                </Button>
              )}
            </SettingsRow>
          )}
        {machine && (
          <>
            <SettingsRow
              label={m.settings_machines_change_mode()}
              description={
                desktop ? m.settings_machines_mode_desktop_owned() : undefined
              }
            >
              <Button
                variant="outline"
                size="sm"
                disabled={
                  pending || desktop || report?.installation?.state === "absent"
                }
                onClick={() => onManage(machine, "mode")}
              >
                {m.settings_machines_change_mode()}
              </Button>
            </SettingsRow>
            <SettingsRow
              label={m.settings_machines_stop()}
              description={m.settings_machines_stop_description()}
            >
              <Button
                variant="destructive"
                size="sm"
                disabled={
                  pending ||
                  report?.phase === "runtimeStopped" ||
                  report?.phase === "stopping" ||
                  report?.compatibility === false ||
                  (report?.phase === "connected" && !report.lifecycle)
                }
                onClick={() => onManage(machine, "stop")}
              >
                {m.settings_machines_stop()}
              </Button>
            </SettingsRow>
          </>
        )}
        {!machine &&
          report?.localClient &&
          report.phase !== "stopping" &&
          (!report.connected ||
            !["connected", "restarted"].includes(report.phase)) && (
            <SettingsRow
              label={m.settings_machines_connection()}
              error={connectError ?? undefined}
            >
              <Button
                size="sm"
                variant="outline"
                disabled={pending || connecting}
                aria-busy={connecting || undefined}
                onClick={() => void connect()}
              >
                {m.settings_machines_connect()}
              </Button>
            </SettingsRow>
          )}
        {!machine && report?.lifecycle && (
          <SettingsRow
            label={m.settings_machines_stop()}
            description={m.settings_machines_stop_description()}
          >
            <Button
              variant="destructive"
              size="sm"
              disabled={pending || report.lifecycle.stopping}
              onClick={() => setLocalStop(report.lifecycle)}
            >
              {m.settings_machines_stop()}
            </Button>
          </SettingsRow>
        )}
      </SettingsGroup>
      {machine && (
        <MachineProfileSection profile={profile} focused={focusProfile} />
      )}
      {machine && (
        <SavedMachineConnection
          machine={machine}
          connected={report?.connected === true}
          onConnect={() => onConnect(machine)}
          onEditAddress={() => onEditAddress(machine)}
          onRefresh={onRefreshCatalog}
        />
      )}
      {localStop && (
        <LocalMachineStopDialog
          status={localStop}
          onClose={() => setLocalStop(null)}
          onRefresh={refresh}
        />
      )}
    </SettingsOwnerBlock>
  );
}

function SavedMachineConnection({
  machine,
  connected,
  onConnect,
  onEditAddress,
  onRefresh,
}: {
  machine: SshSavedMachine;
  connected: boolean;
  onConnect: () => void;
  onEditAddress: () => void;
  onRefresh: () => void;
}) {
  const actions = useSavedMachineActions(machine.machine.id, onRefresh);
  const [confirming, setConfirming] = useState(false);
  return (
    <>
      <SettingsGroup>
        <SettingsRow
          label={m.settings_machines_ssh_address()}
          description={machine.address}
        >
          <Button variant="outline" size="sm" onClick={onEditAddress}>
            {m.settings_machines_change_address()}
          </Button>
        </SettingsRow>
        <SettingsRow
          label={m.settings_machines_connection()}
          description={m.settings_machines_disconnect_note()}
        >
          <Button
            variant="outline"
            size="sm"
            onClick={onConnect}
            disabled={actions.pending}
          >
            {m.settings_machines_connect()}
          </Button>
          {connected && (
            <Button
              variant="outline"
              size="sm"
              disabled={actions.pending}
              onClick={() => void actions.perform("disconnect")}
            >
              {m.settings_machines_disconnect()}
            </Button>
          )}
        </SettingsRow>
      </SettingsGroup>
      <AlertDialog
        open={confirming}
        onOpenChange={(open) => {
          if (!actions.pending) setConfirming(open);
        }}
      >
        <AlertDialogTrigger asChild>
          <Button
            className="self-start"
            variant="ghost"
            disabled={actions.pending}
          >
            {m.settings_machines_remove_connection()}
          </Button>
        </AlertDialogTrigger>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {m.settings_machines_remove_title({
                machine: machine.machine.name,
              })}
            </AlertDialogTitle>
            <AlertDialogDescription>
              {m.settings_machines_remove_note()}
            </AlertDialogDescription>
          </AlertDialogHeader>
          {actions.error && (
            <p role="alert" className="text-destructive text-sm">
              {actions.error}
            </p>
          )}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={actions.pending}>
              {m.settings_cancel()}
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={actions.pending}
              onClick={(event) => {
                event.preventDefault();
                void actions.perform("forget").then((removed) => {
                  if (removed) setConfirming(false);
                });
              }}
            >
              {m.settings_machines_remove_connection()}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      {!confirming && actions.error && (
        <p role="alert" className="text-destructive text-sm">
          {actions.error}
        </p>
      )}
    </>
  );
}
