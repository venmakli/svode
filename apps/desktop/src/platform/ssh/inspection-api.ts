import { invokeCommand, NativeChannel } from "@/platform/native/invoke";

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

export type SshInspectionEventDto =
  | { kind: "prompt"; id: string; promptKind: SshPromptKind; text: string }
  | { kind: "inspected"; report: SshHostInspectionDto; supported: boolean }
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
