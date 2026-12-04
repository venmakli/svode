import {
  getActiveCopySession,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import { invokeGitCredentialRequest } from "@/platform/runtime/client";

export type GitCredentialTarget =
  | { kind: "repository"; spacePath: string; remoteUrl: string }
  | { kind: "root_clone"; targetPath: string; remoteUrl: string }
  | {
      kind: "child_clone";
      projectPath: string;
      targetPath: string;
      gitType: string;
      remoteUrl: string;
    };
export type GitCredentialStorage =
  | { kind: "configured_helper" }
  | { kind: "file"; storagePath: string };
export interface GitCredentialPlanDto {
  machineName: string;
  remoteUrl: string;
  authMethod: "https" | "ssh" | "unknown";
  planId: string | null;
  storage: GitCredentialStorage | null;
}
export interface GitCredentialPlan extends GitCredentialPlanDto {
  readonly target: GitCredentialTarget;
  readonly copySession: number | undefined;
}
export type GitCredentialOutcome = "saved" | "failed" | "unknown";

function sessionFor(target: GitCredentialTarget): number | undefined {
  const path =
    target.kind === "repository"
      ? target.spacePath
      : target.kind === "child_clone"
        ? target.projectPath
        : undefined;
  if (!isRemoteCopyKey(path)) return undefined;
  const session = getActiveCopySession();
  if (session === undefined)
    throw new Error("Git credential copy is not admitted");
  return session;
}

export async function prepareGitCredentials(
  target: GitCredentialTarget,
): Promise<GitCredentialPlan> {
  const copySession = sessionFor(target);
  const plan = await invokeGitCredentialRequest<GitCredentialPlanDto>(
    { type: "prepare_git_credentials", target },
    copySession,
  );
  return { ...plan, target, copySession };
}

export function saveGitCredentials(
  plan: GitCredentialPlan,
  username: string,
  password: string,
): Promise<void> {
  if (!plan.planId)
    return Promise.reject(new Error("Git credential plan unavailable"));
  return invokeGitCredentialRequest(
    {
      type: "save_git_credentials",
      target: plan.target,
      planId: plan.planId,
      username,
      password,
    },
    plan.copySession,
  );
}

export function checkGitCredentials(
  plan: GitCredentialPlan,
): Promise<GitCredentialOutcome> {
  if (!plan.planId) return Promise.resolve("unknown");
  // A repaired channel may have a new session id. The request still names
  // the exact originally issued copy and only checks a non-secret receipt.
  return invokeGitCredentialRequest(
    { type: "check_git_credentials", target: plan.target, planId: plan.planId },
    sessionFor(plan.target),
  );
}
