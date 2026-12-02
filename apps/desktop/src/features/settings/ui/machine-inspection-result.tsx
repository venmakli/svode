import * as m from "@/paraglide/messages.js";
import type {
  SshHostInspectionDto,
  SshRuntimeRecordDto,
} from "../api/machine-api";

function installationLabel(runtime: SshRuntimeRecordDto) {
  return runtime.kind === "desktop"
    ? m.settings_machines_inspection_desktop({ version: runtime.version })
    : m.settings_machines_inspection_standalone({ version: runtime.version });
}

export function MachineInspectionResult({
  address,
  report,
  supported,
  changeAttempted,
  clientTooOld,
}: {
  address: string;
  report: SshHostInspectionDto;
  supported: boolean;
  changeAttempted?: boolean;
  clientTooOld?: boolean;
}) {
  const { installation } = report;
  return (
    <div className="grid gap-4">
      <dl className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-2 text-sm">
        <dt className="text-muted-foreground">{m.settings_machines_host()}</dt>
        <dd className="wrap-break-word">{address}</dd>
        <dt className="text-muted-foreground">
          {m.settings_machines_account()}
        </dt>
        <dd className="wrap-break-word">{report.account}</dd>
        <dt className="text-muted-foreground">
          {m.settings_machines_platform()}
        </dt>
        <dd className="wrap-break-word">
          {report.operatingSystem} / {report.architecture}
        </dd>
        <dt className="text-muted-foreground">
          {m.settings_machines_installation()}
        </dt>
        <dd className="wrap-break-word">
          {installation.state === "installed"
            ? installationLabel(installation.active)
            : installation.state === "absent"
              ? m.settings_machines_inspection_absent()
              : m.settings_machines_inspection_unknown()}
        </dd>
        {installation.state === "installed" && installation.pending && (
          <>
            <dt className="text-muted-foreground">
              {m.settings_machines_pending_update()}
            </dt>
            <dd className="wrap-break-word">
              {installationLabel(installation.pending.candidate)}
              {installation.pending.error && (
                <span className="block text-destructive">
                  {installation.pending.error}
                </span>
              )}
            </dd>
          </>
        )}
      </dl>
      {!supported ? (
        <p role="alert" className="text-sm text-destructive">
          {m.settings_machines_unsupported()}
        </p>
      ) : installation.state === "unknown" ? (
        <p
          role="alert"
          className="text-sm whitespace-pre-wrap wrap-break-word text-destructive"
        >
          {installation.reason}
        </p>
      ) : installation.state === "absent" ? (
        <p className="text-muted-foreground text-sm">
          {m.settings_machines_installation_required()}
        </p>
      ) : !installation.active.sshBridge ? (
        <p className="text-muted-foreground text-sm">
          {installation.active.kind === "desktop"
            ? m.settings_machines_update_desktop()
            : clientTooOld
              ? m.runtime_connection_update_client()
              : m.settings_machines_update_standalone()}
        </p>
      ) : (
        <p className="text-muted-foreground text-sm">
          {m.settings_machines_bridge_available()}
        </p>
      )}
      <p className="text-muted-foreground text-sm">
        {changeAttempted
          ? m.settings_machines_current_state_note()
          : m.settings_machines_readonly_note()}
      </p>
    </div>
  );
}
