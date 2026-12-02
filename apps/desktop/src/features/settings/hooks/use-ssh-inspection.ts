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
            if ("viewId" in event) pendingAction.current = undefined;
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
    setStep({ kind: "checking", action: request.kind });
    try {
      await actOnSshInspection(id, step.viewId, request);
    } catch (error) {
      if (attempt.current === id) {
        cancel();
        setStep(failure(error));
      }
    }
  }

  return { address, setAddress, step, start, answer, action, edit, reset };
}
