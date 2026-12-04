import { useCallback, useEffect, useRef, useState } from "react";
import {
  actOnSshInspection,
  answerSshInspection,
  cancelSshInspection,
  startSshInspection,
  type SshInspectionEventDto,
  type SshInspectionAction,
  type SshSavedTarget,
} from "../api/machine-api";

export type SshInspectionStep =
  | { kind: "address" }
  | { kind: "checking"; action?: SshInspectionAction["kind"] }
  | Exclude<SshInspectionEventDto, { kind: "connecting" }>;

function failure(
  error: unknown,
): Extract<SshInspectionStep, { kind: "failed" }> {
  if (typeof error === "object" && error !== null && "message" in error) {
    return {
      kind: "failed",
      code: "code" in error ? String(error.code) : "SSH_FAILED",
      message: String(error.message),
    };
  }
  return { kind: "failed", code: "SSH_FAILED", message: String(error) };
}

/** A login attempt belongs to this dialog's lifetime. Its replies never land
 * in React state or a reusable credentials store. */
export function useSshInspection(initialAddress = "") {
  const [address, setAddress] = useState(initialAddress);
  const [step, setStep] = useState<SshInspectionStep>({ kind: "address" });
  const [pendingAuth, setPendingAuth] = useState<Extract<
    SshInspectionStep,
    { kind: "provision_auth_connection_lost" }
  > | null>(null);
  const attempt = useRef<string | null>(null);
  const pendingAction = useRef<SshInspectionAction["kind"] | undefined>(
    undefined,
  );

  const cancel = useCallback(() => {
    const id = attempt.current;
    attempt.current = null;
    pendingAction.current = undefined;
    if (id) void cancelSshInspection(id).catch(() => {});
  }, []);

  useEffect(() => cancel, [cancel]);

  const reset = useCallback(() => {
    cancel();
    setStep({ kind: "address" });
    setPendingAuth(null);
    setAddress(initialAddress);
  }, [cancel, initialAddress]);

  const edit = useCallback(() => {
    cancel();
    setStep({ kind: "address" });
  }, [cancel]);

  const start = useCallback(
    async (target?: SshSavedTarget) => {
      const destination = address.trim();
      if (
        !destination &&
        (!target || ("changeAddress" in target && target.changeAddress))
      )
        return;
      cancel();
      setAddress(destination);
      const id = crypto.randomUUID();
      attempt.current = id;
      setStep({ kind: "checking" });
      try {
        await startSshInspection(
          id,
          destination,
          (event) => {
            if (attempt.current !== id) return;
            if (event.kind === "connecting") {
              setAddress(event.address);
              setStep({ kind: "checking" });
              return;
            }
            if (event.kind === "failed") attempt.current = null;
            const completedAction = pendingAction.current;
            if (event.kind === "provision_auth_connection_lost")
              setPendingAuth(event);
            else if (
              event.kind === "provision_progress" ||
              event.kind === "project_ready" ||
              event.kind === "provision_auth" ||
              (event.kind === "projects" &&
                (completedAction === "check_provision_credentials" ||
                  completedAction === "cancel_provision_credentials"))
            )
              setPendingAuth(null);
            if (
              "viewId" in event ||
              event.kind === "project_ready" ||
              event.kind === "provision_progress" ||
              event.kind === "provision_connection_lost" ||
              event.kind === "provision_auth_connection_lost"
            )
              pendingAction.current = undefined;
            setStep(event);
          },
          target,
        );
      } catch (error) {
        if (attempt.current === id) {
          cancel();
          setStep(failure(error));
        }
      }
    },
    [address, cancel],
  );

  async function answer(promptId: string, response: string) {
    const id = attempt.current;
    if (!id || step.kind !== "prompt" || step.id !== promptId) return;
    setStep({ kind: "checking", action: pendingAction.current });
    try {
      await answerSshInspection(id, promptId, response);
    } catch (error) {
      if (attempt.current === id) {
        cancel();
        setStep(failure(error));
      }
    }
  }

  async function action(request: SshInspectionAction) {
    const id = attempt.current;
    if (!id || !("viewId" in step) || pendingAction.current !== undefined)
      return;
    pendingAction.current = request.kind;
    const recovery =
      request.kind === "save_provision_credentials" &&
      step.kind === "provision_auth"
        ? {
            kind: "provision_auth_connection_lost" as const,
            machine: step.machine,
            request: step.request,
            planId: request.submission.planId,
          }
        : request.kind === "check_provision_credentials" && "machine" in step
          ? {
              kind: "provision_auth_connection_lost" as const,
              machine: step.machine,
              request: request.request,
              planId: request.planId,
            }
          : null;
    if (recovery) setPendingAuth(recovery);
    if (request.kind === "cancel_provision_credentials") setPendingAuth(null);
    setStep({ kind: "checking", action: request.kind });
    try {
      await actOnSshInspection(id, step.viewId, request);
    } catch (error) {
      if (attempt.current === id && pendingAction.current === request.kind) {
        cancel();
        // A failed dispatch may be after the host accepted the save. Preserve
        // only the non-secret receipt check intent, never the submission.
        setStep(recovery ?? failure(error));
      }
    }
  }

  return {
    address,
    setAddress,
    step,
    start,
    answer,
    action,
    edit,
    reset,
    pendingAuth,
    dismissPendingAuth: () => setPendingAuth(null),
  };
}
