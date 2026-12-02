import { invokeCommand, NativeChannel } from "@/platform/native/invoke";
import { openDialog } from "@/platform/native/dialog";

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

export type SshInspectionAction =
  | { kind: "refresh" }
  | { kind: "install"; archive: string }
  | { kind: "update_status" }
  | { kind: "confirm_update"; confirmation: string };

export type SshInspectionEventDto =
  | { kind: "prompt"; id: string; promptKind: SshPromptKind; text: string }
  | {
      kind: "inspected";
      report: SshHostInspectionDto;
      supported: boolean;
      viewId: string;
      clientVersion: string;
      clientTooOld: boolean;
      pendingUpdate: boolean;
      offer: SshInstallOffer | null;
      notice: string | null;
      changeAttempted: boolean;
      update: SshUpdateWorkDto | null;
    }
  | { kind: "failed"; code: string; message: string };

export function startSshInspection(
  attemptId: string,
  address: string,
  onEvent: (event: SshInspectionEventDto) => void,
) {
  const events = new NativeChannel<SshInspectionEventDto>(onEvent);
  return invokeCommand<void>("ssh_inspect_start", {
    attemptId,
    address,
    events,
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
