import { retryLocalHomeRuntime } from "@/platform/runtime/client";
import { invokeCommand } from "@/platform/native/invoke";
import type { ProjectConnectionPhase } from "@/platform/runtime/connection";
import type {
  SshActiveWorkDto,
  SshHostInspectionDto,
  SshParticipantProfile,
} from "./inspection-api";

export type RuntimeMode = "on_demand" | "permanent";
export type MachineIntent = "status" | "stop" | "mode";
export type MachineControlResult = "stop_requested" | "mode_changed";
export type RuntimeGuaranteesDto = {
  mode: RuntimeMode;
  supervisor:
    | "systemd"
    | "launchd_aqua"
    | "launchd_background"
    | "task_scheduler"
    | "detached"
    | "foreground";
  lastLogout: "yes" | "no" | "unknown";
  bootStart: "without_login" | "after_login" | "not_started" | "unknown";
  condition:
    | "linger_enabled"
    | "linger_disabled"
    | "linger_unknown"
    | "graphical_session"
    | "interactive_session"
    | "background_session"
    | "no_user_manager"
    | "user_manager_unavailable"
    | "foreground_process";
  action:
    | "enable_linger"
    | "check_linger"
    | "keep_graphical_session"
    | "keep_interactive_session"
    | "configure_supervisor"
    | "connect_explicitly";
};

export type LifecycleStatusDto = {
  instanceId: string;
  guarantees: RuntimeGuaranteesDto;
  stopping: boolean;
  work: SshActiveWorkDto[];
  confirmation: string;
};

export type MachineReportDto = {
  phase: ProjectConnectionPhase;
  diagnostic: string | null;
  version: string | null;
  compatibility: boolean | null;
  guarantees: RuntimeGuaranteesDto | null;
  lifecycle: LifecycleStatusDto | null;
  installation: SshHostInspectionDto["installation"] | null;
  serviceEnabled: boolean | null;
  cleanupPending: boolean;
  connected: boolean;
  localClient?: boolean;
};

export type StopOutcomeDto =
  | { outcome: "stopping" }
  | { outcome: "needs_confirmation"; status: LifecycleStatusDto };

export function readMachineStatus(machineId?: string) {
  return invokeCommand<MachineReportDto>("ssh_machine_status", {
    machineId,
  });
}

export function disconnectMachine(machineId: string) {
  return invokeCommand<void>("ssh_machine_disconnect", { machineId });
}

export function forgetMachine(machineId: string) {
  return invokeCommand<void>("ssh_machine_forget", { machineId });
}

/** Explicit own-machine admission; reading Machine status never starts it. */
export function connectLocalMachine(): Promise<void> {
  return retryLocalHomeRuntime();
}

export type LocalUpdateResult =
  | { outcome: "waiting"; work: SshActiveWorkDto[]; updateConfirmation: string }
  | { outcome: "blocked"; work: SshActiveWorkDto[] }
  | { outcome: "updating" | "check_status" };

export function localMachineUpdate(confirmation?: string) {
  return invokeCommand<LocalUpdateResult>("local_machine_update", {
    confirmation,
  });
}

export function stopLocalMachine(instanceId: string, confirmation: string) {
  return invokeCommand<StopOutcomeDto>("local_machine_stop", {
    instanceId,
    confirmation,
  });
}

export type ProfileSnapshot = {
  participantId: string;
  profile: SshParticipantProfile | null;
  revision: string;
};
export type ProfileMutation = {
  status: "saved" | "conflict";
  canonical: ProfileSnapshot;
};

export function readOwnerProfile(machineId: string) {
  return invokeCommand<ProfileSnapshot>("ssh_read_owner_profile", {
    machineId,
  });
}

export function updateOwnerProfile(
  machineId: string,
  expected: ProfileSnapshot,
  profile: SshParticipantProfile,
) {
  return invokeCommand<ProfileMutation>("ssh_update_owner_profile", {
    machineId,
    participantId: expected.participantId,
    expectedRevision: expected.revision,
    profile,
  });
}
