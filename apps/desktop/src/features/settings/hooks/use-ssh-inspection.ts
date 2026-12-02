import { useCallback, useEffect, useRef, useState } from "react";
import {
  answerSshInspection,
  cancelSshInspection,
  startSshInspection,
  type SshInspectionEventDto,
} from "../api/machine-api";

export type SshInspectionStep =
  | { kind: "address" }
  | { kind: "checking" }
  | SshInspectionEventDto;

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
export function useSshInspection() {
  const [address, setAddress] = useState("");
  const [step, setStep] = useState<SshInspectionStep>({ kind: "address" });
  const attempt = useRef<string | null>(null);

  const cancel = useCallback(() => {
    const id = attempt.current;
    attempt.current = null;
    if (id) void cancelSshInspection(id).catch(() => {});
  }, []);

  useEffect(() => cancel, [cancel]);

  const reset = useCallback(() => {
    cancel();
    setStep({ kind: "address" });
    setAddress("");
  }, [cancel]);

  const edit = useCallback(() => {
    cancel();
    setStep({ kind: "address" });
  }, [cancel]);

  async function start() {
    const destination = address.trim();
    if (!destination) return;
    cancel();
    setAddress(destination);
    const id = crypto.randomUUID();
    attempt.current = id;
    setStep({ kind: "checking" });
    try {
      await startSshInspection(id, destination, (event) => {
        if (attempt.current !== id) return;
        if (event.kind !== "prompt") attempt.current = null;
        setStep(event);
      });
    } catch (error) {
      if (attempt.current === id) {
        cancel();
        setStep(failure(error));
      }
    }
  }

  async function answer(promptId: string, response: string) {
    const id = attempt.current;
    if (!id || step.kind !== "prompt" || step.id !== promptId) return;
    setStep({ kind: "checking" });
    try {
      await answerSshInspection(id, promptId, response);
    } catch (error) {
      if (attempt.current === id) {
        cancel();
        setStep(failure(error));
      }
    }
  }

  return { address, setAddress, step, start, answer, edit, reset };
}
