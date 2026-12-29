import * as m from "@/paraglide/messages.js";
import type {
  MachineReportDto,
  RuntimeGuaranteesDto,
  RuntimeMode,
} from "../api/machine-api";

export function machineModeLabel(mode: RuntimeMode) {
  return mode === "permanent"
    ? m.settings_machines_mode_permanent()
    : m.settings_machines_mode_on_demand();
}

export function effectiveMode(report: MachineReportDto): RuntimeMode | null {
  return (
    report.guarantees?.mode ??
    (report.serviceEnabled === null
      ? null
      : report.serviceEnabled
        ? "permanent"
        : "on_demand")
  );
}

export function machineModeSummary(report: MachineReportDto | null) {
  const mode = report && effectiveMode(report);
  return mode ? machineModeLabel(mode) : m.settings_machines_unknown();
}

export function serverIndicatorHint(
  report: MachineReportDto,
  platform: string,
) {
  if (
    !report.localClient ||
    report.installation?.state !== "installed" ||
    report.installation.active.kind !== "desktop"
  )
    return;
  const mode = effectiveMode(report);
  const afterQuit =
    mode === "permanent"
      ? m.settings_machines_quit_service()
      : mode === "on_demand"
        ? m.settings_machines_quit_on_demand()
        : m.settings_machines_quit_unknown();
  if (/^mac/i.test(platform))
    return m.settings_machines_indicator_mac({ afterQuit });
  if (/^win/i.test(platform))
    return m.settings_machines_indicator_windows({ afterQuit });
  if (/^linux/i.test(platform))
    return m.settings_machines_indicator_linux({ afterQuit });
}

export function lastLogoutLabel(guarantees: RuntimeGuaranteesDto | null) {
  switch (guarantees?.lastLogout) {
    case "yes":
      return m.settings_machines_yes();
    case "no":
      return m.settings_machines_no();
    default:
      return m.settings_machines_unknown();
  }
}

export function bootStartLabel(report: MachineReportDto) {
  if (effectiveMode(report) === "on_demand")
    return m.settings_machines_boot_not_started();
  switch (report.guarantees?.bootStart) {
    case "without_login":
      return m.settings_machines_boot_without_login();
    case "after_login":
      return m.settings_machines_boot_after_login();
    case "not_started":
      return m.settings_machines_boot_not_started();
    default:
      return m.settings_machines_unknown();
  }
}

export function guaranteeCondition(guarantees: RuntimeGuaranteesDto) {
  switch (guarantees.condition) {
    case "linger_enabled":
      return m.settings_machines_condition_linger_enabled();
    case "linger_disabled":
      return m.settings_machines_condition_linger_disabled();
    case "linger_unknown":
      return m.settings_machines_condition_linger_unknown();
    case "graphical_session":
      return m.settings_machines_condition_graphical();
    case "interactive_session":
      return m.settings_machines_condition_interactive();
    case "background_session":
      return m.settings_machines_condition_background();
    case "no_user_manager":
      return m.settings_machines_condition_no_manager();
    case "user_manager_unavailable":
      return m.settings_machines_condition_manager_unavailable();
    case "foreground_process":
      return m.settings_machines_condition_foreground();
  }
}

export function guaranteeAction(guarantees: RuntimeGuaranteesDto) {
  switch (guarantees.action) {
    case "enable_linger":
      return m.settings_machines_action_enable_linger();
    case "check_linger":
      return m.settings_machines_action_check_linger();
    case "keep_graphical_session":
      return m.settings_machines_action_keep_graphical();
    case "keep_interactive_session":
      return m.settings_machines_action_keep_interactive();
    case "configure_supervisor":
      return m.settings_machines_action_configure_supervisor();
    case "connect_explicitly":
      return m.settings_machines_action_connect();
  }
}

export function desiredMode(report: MachineReportDto): RuntimeMode | null {
  if (
    report.installation?.state !== "installed" ||
    report.installation.active.kind !== "standalone" ||
    report.serviceEnabled === null
  )
    return null;
  if (
    report.phase !== "runtimeStopped" &&
    !(
      report.phase === "connected" &&
      report.lifecycle &&
      !report.lifecycle.stopping
    )
  )
    return null;
  return report.serviceEnabled
    ? "on_demand"
    : report.cleanupPending
      ? "on_demand"
      : "permanent";
}
