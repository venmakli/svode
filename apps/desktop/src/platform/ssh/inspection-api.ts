import { invokeCommand, NativeChannel } from "@/platform/native/invoke";
import type { GitCredentialPlanDto } from "@/platform/git/git-credentials";
import { openDialog } from "@/platform/native/dialog";
import type {
  MachineControlResult,
  MachineIntent,
  MachineReportDto,
  RuntimeMode,
} from "./machines-api";

export type SshRuntimeRecordDto = {
  kind: "desktop" | "standalone";
  version: string;
  sshBridge?: boolean;
};

export type SshPendingUpdateDto = {
  id: string;
  candidate: SshRuntimeRecordDto;
  restarting: boolean;
  confirmationQueued: boolean;
  error: string | null;
};

export type SshHostInspectionDto = {
  account: string;
  operatingSystem: string;
  architecture: string;
  installation:
    | { state: "absent" }
    | {
        state: "installed";
        active: SshRuntimeRecordDto;
        pending: SshPendingUpdateDto | null;
      }
    | { state: "unknown"; code: string; reason: string };
};

export type SshPromptKind = "secret" | "confirm" | "notice";

export type SshInstallOffer = "install" | "update";

export type SshActiveWorkDto =
  | {
      id: number;
      kind: "operation";
      operation: string;
      address:
        | { scope: "host" }
        | {
            scope: "project";
            project: { machineId: string; projectId: string };
          }
        | {
            scope: "space";
            project: { machineId: string; projectId: string };
            spaceId: string | null;
          };
    }
  | {
      id: number;
      kind: "agent_turn";
      agent: string;
      session: { agent: string; namespace: string; sessionId: string } | null;
      cwd: string;
    };

export type SshUpdateWorkDto = {
  work: SshActiveWorkDto[];
  updateConfirmation: string | null;
};

export type SshMachineIdentity = { id: string; name: string };
export type SshSavedMachine = { machine: SshMachineIdentity; address: string };
export type SshProjectAddress = { machineId: string; projectId: string };
export type SshKnownProject = { address: SshProjectAddress; path: string };
export type SshParticipantProfile = { name: string; email: string };
export type SshProjectSelection =
  | { kind: "registered"; address: SshProjectAddress }
  | { kind: "path"; path: string };

export type ProjectProvisionRequest =
  | {
      kind: "create";
      name: string;
      icon: string;
      description: string | null;
      path: string;
    }
  | { kind: "clone"; url: string; targetPath: string };
export type ProvisionKey = { instanceId: string; key: string };
export type PendingProvision = {
  machineId: string;
  key: ProvisionKey;
  operation: string;
  path: string;
};

export type SshInspectionAction =
  | { kind: "refresh" }
  | { kind: "connect" }
  | { kind: "confirm_profile"; profile: SshParticipantProfile }
  | { kind: "select_project"; selection: SshProjectSelection }
  | { kind: "list_projects" }
  | { kind: "provision_project"; request: ProjectProvisionRequest }
  | {
      kind: "save_provision_credentials";
      submission: { planId: string; username: string; password: string };
    }
  | {
      kind: "check_provision_credentials";
      request: ProjectProvisionRequest;
      planId: string;
    }
  | { kind: "cancel_provision_credentials" }
  | { kind: "check_provision"; key: ProvisionKey }
  | { kind: "forget_provision"; key: ProvisionKey }
  | { kind: "install"; archive: string }
  | { kind: "update_status" }
  | { kind: "confirm_update"; confirmation: string }
  | { kind: "stop_machine"; confirmation: string }
  | {
      kind: "set_machine_mode";
      mode: RuntimeMode;
      confirmation: string | null;
    };

export type SshInspectionEventDto =
  | { kind: "connecting"; address: string }
  | { kind: "prompt"; id: string; promptKind: SshPromptKind; text: string }
  | {
      kind: "inspected";
      report: SshHostInspectionDto;
      supported: boolean;
      viewId: string;
      clientVersion: string;
      clientTooOld: boolean;
      pendingUpdate: boolean;
      canConnect: boolean;
      offer: SshInstallOffer | null;
      notice: string | null;
      changeAttempted: boolean;
      update: SshUpdateWorkDto | null;
    }
  | {
      kind: "profile";
      machine: SshMachineIdentity;
      proposed: SshParticipantProfile;
      viewId: string;
      notice: string | null;
    }
  | {
      kind: "projects";
      machine: SshMachineIdentity;
      projects: SshKnownProject[];
      canProvision?: boolean;
      pending?: PendingProvision[];
      unknownKey?: ProvisionKey | null;
      viewId: string;
      notice: string | null;
    }
  | {
      kind: "provision_auth";
      viewId: string;
      machine: SshMachineIdentity;
      request: ProjectProvisionRequest;
      plan: GitCredentialPlanDto;
      notice: string | null;
    }
  | {
      kind: "provision_auth_connection_lost";
      machine: SshMachineIdentity;
      request: ProjectProvisionRequest;
      planId: string;
    }
  | {
      kind: "provision_auth_unconfirmed";
      viewId: string;
      machine: SshMachineIdentity;
      request: ProjectProvisionRequest;
      planId: string;
    }
  | { kind: "provision_progress"; phase: string; percent: number }
  | { kind: "provision_connection_lost"; machine: SshMachineIdentity }
  | { kind: "project_ready"; key: string }
  | {
      kind: "manage_machine";
      viewId: string;
      report: MachineReportDto;
      intent: MachineIntent;
      inventoryChanged: boolean;
    }
  | { kind: "machine_control_finished"; result: MachineControlResult }
  | { kind: "recovered" }
  | { kind: "failed"; code: string; message: string };

export type SshSavedTarget =
  | { savedCopy: string; recoveryCopySession?: number; registryOnly?: boolean }
  | {
      savedMachine: string;
      linkOrigin?: SshProjectAddress;
      changeAddress?: boolean;
      machineIntent?: MachineIntent;
    };

export function listSavedMachines() {
  return invokeCommand<SshSavedMachine[]>("ssh_saved_machines");
}

export function startSshInspection(
  attemptId: string,
  address: string,
  onEvent: (event: SshInspectionEventDto) => void,
  target?: SshSavedTarget,
) {
  const events = new NativeChannel<SshInspectionEventDto>(onEvent);
  return invokeCommand<void>("ssh_inspect_start", {
    attemptId,
    address,
    events,
    ...target,
  });
}

export function answerSshInspection(
  attemptId: string,
  promptId: string,
  answer: string,
) {
  return invokeCommand<void>("ssh_inspect_answer", {
    attemptId,
    promptId,
    answer,
  });
}

export function cancelSshInspection(attemptId: string) {
  return invokeCommand<void>("ssh_inspect_cancel", { attemptId });
}

export function actOnSshInspection(
  attemptId: string,
  viewId: string,
  action: SshInspectionAction,
) {
  return invokeCommand<void>("ssh_inspect_action", {
    attemptId,
    viewId,
    action,
  });
}

export async function chooseStandaloneArchive(): Promise<string | null> {
  const path = await openDialog({
    multiple: false,
    directory: false,
    filters: [{ name: "Svode standalone archive", extensions: ["gz"] }],
  });
  return typeof path === "string" ? path : null;
}
