import * as m from "@/paraglide/messages.js";
import { Alert, AlertDescription } from "@/components/ui/alert";
import {
  connectionLabel,
  connectionReason,
} from "@/features/runtime-connection/connection";
import type { MachineReportDto } from "../api/machine-api";
import {
  bootStartLabel,
  effectiveMode,
  guaranteeAction,
  guaranteeCondition,
  lastLogoutLabel,
  machineModeLabel,
  machineModeSummary,
} from "../model/machine-facts";

export function MachineWorkFacts({ report }: { report: MachineReportDto }) {
  const installed =
    report.installation?.state === "installed" ? report.installation : null;
  const pending = installed?.pending;
  const configured =
    report.serviceEnabled === null
      ? null
      : report.serviceEnabled
        ? "permanent"
        : "on_demand";
  function value(value: string | null) {
    return value ?? m.settings_machines_unknown();
  }
  return (
    <div className="flex min-w-0 flex-col gap-3 text-sm">
      <dl className="grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-x-3 gap-y-2">
        <dt className="text-muted-foreground">
          {report.phase === "runtimeStopped"
            ? m.settings_machines_installed_version()
            : m.settings_machines_runtime_version()}
        </dt>
        <dd className="wrap-break-word">{value(report.version)}</dd>
        {installed &&
          report.version &&
          installed.active.version !== report.version && (
            <>
              <dt className="text-muted-foreground">
                {m.settings_machines_installation()}
              </dt>
              <dd>{installed.active.version}</dd>
            </>
          )}
        <dt className="text-muted-foreground">
          {m.settings_machines_compatibility()}
        </dt>
        <dd>
          {report.compatibility === null
            ? m.settings_machines_not_checked()
            : report.compatibility
              ? m.settings_machines_compatible()
              : connectionLabel(report.phase)}
        </dd>
        <dt className="text-muted-foreground">{m.settings_machines_mode()}</dt>
        <dd>{machineModeSummary(report)}</dd>
        {configured &&
          report.guarantees &&
          effectiveMode(report) !== configured && (
            <>
              <dt className="text-muted-foreground">
                {m.settings_machines_configured_mode()}
              </dt>
              <dd>{machineModeLabel(configured)}</dd>
            </>
          )}
        {!report.embedded && (
          <>
            <dt className="text-muted-foreground">
              {m.settings_machines_after_logout()}
            </dt>
            <dd>{lastLogoutLabel(report.guarantees)}</dd>
            <dt className="text-muted-foreground">
              {m.settings_machines_after_boot()}
            </dt>
            <dd>{bootStartLabel(report)}</dd>
          </>
        )}
      </dl>
      {report.embedded && (
        <p className="text-muted-foreground">
          {m.settings_machines_embedded_description()}
        </p>
      )}
      {report.guarantees && (
        <p className="text-muted-foreground">
          {guaranteeCondition(report.guarantees)}{" "}
          {guaranteeAction(report.guarantees)}
        </p>
      )}
      {pending && (
        <Alert>
          <AlertDescription>
            {pending.restarting
              ? m.settings_machines_pending_update()
              : m.settings_machines_update_waits()}{" "}
            · {pending.candidate.version}
            {pending.error && (
              <span className="block wrap-break-word">{pending.error}</span>
            )}
          </AlertDescription>
        </Alert>
      )}
      {report.cleanupPending && (
        <Alert>
          <AlertDescription>
            {m.settings_machines_service_cleanup()}
          </AlertDescription>
        </Alert>
      )}
      {connectionReason(report.phase) && (
        <p className="text-muted-foreground">
          {report.phase === "hostUnavailable" && !report.connected
            ? m.settings_machines_machine_unreachable_note()
            : connectionReason(report.phase)}
        </p>
      )}
      {report.diagnostic && (
        <p
          role="status"
          className="text-muted-foreground whitespace-pre-wrap wrap-break-word max-h-32 overflow-y-auto"
        >
          {report.diagnostic}
        </p>
      )}
    </div>
  );
}
