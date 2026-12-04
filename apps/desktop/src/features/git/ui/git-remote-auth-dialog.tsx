import type { FormEvent } from "react";
import { AlertTriangle, KeyRound, LockKeyhole, RefreshCw } from "lucide-react";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import type { GitAuthChallenge, GitRemoteAuthCredentials } from "../model";
import type {
  GitCredentialPlanDto,
  GitCredentialTarget,
} from "../api/git-credential-actions";
import { useGitCredentialPlan } from "../hooks/use-git-credential-plan";
import * as m from "@/paraglide/messages.js";

export interface GitRemoteAuthDialogProps {
  open: boolean;
  target?: GitCredentialTarget | null;
  /** Pre-open provisioning already owns an authenticated inspection channel. */
  inspection?: {
    plan: GitCredentialPlanDto;
    unknown?: boolean;
    save: (
      planId: string,
      credentials: GitRemoteAuthCredentials,
    ) => Promise<void>;
    check: (planId: string) => Promise<void>;
  };
  challenge: GitAuthChallenge | null;
  saving: boolean;
  error: string | null;
  onOpenChange: (open: boolean) => void;
  onSaveAndRetry: () => Promise<void>;
}

export function GitRemoteAuthDialog({
  open,
  target,
  inspection,
  challenge,
  saving,
  error,
  onOpenChange,
  onSaveAndRetry,
}: GitRemoteAuthDialogProps) {
  const state = useGitCredentialPlan(
    open && !inspection,
    target,
    onSaveAndRetry,
  );
  const plan = inspection?.plan ?? state.plan;
  const unknown = inspection?.unknown ?? state.unknown;
  const busy = saving || state.busy;
  const isHttps =
    plan?.authMethod === "https" && !!plan.planId && !!plan.storage && !unknown;
  const remoteLabel = plan?.remoteUrl ?? remoteDisplayLabel(challenge);

  const submit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!isHttps || busy || !plan?.planId) return;
    const username =
      (
        event.currentTarget.elements.namedItem(
          "username",
        ) as HTMLInputElement | null
      )?.value ?? "";
    const password =
      (
        event.currentTarget.elements.namedItem(
          "password",
        ) as HTMLInputElement | null
      )?.value ?? "";
    // Do not keep a token in DOM, React state, or the retry intent.
    event.currentTarget.reset();
    if (inspection) {
      void inspection.save(plan.planId, { username, password });
    } else {
      void state.submit(username, password);
    }
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        if (busy) return;
        onOpenChange(nextOpen);
      }}
    >
      <DialogContent className="w-[calc(100vw-2rem)] max-w-[480px] overflow-hidden sm:max-w-[480px]">
        <DialogHeader className="min-w-0">
          <DialogTitle>{m.git_remote_auth_title()}</DialogTitle>
          <DialogDescription className="break-words">
            {m.git_remote_auth_description({
              operation: operationLabel(challenge?.operation ?? "unknown"),
            })}
          </DialogDescription>
        </DialogHeader>

        <form className="flex min-w-0 flex-col gap-4" onSubmit={submit}>
          <div className="flex min-w-0 flex-col gap-1 text-sm">
            <span className="font-medium">
              {m.git_remote_auth_remote_label()}
            </span>
            <span className="break-all text-muted-foreground">
              {remoteLabel}
            </span>
          </div>

          {plan && (
            <Alert>
              <LockKeyhole />
              <AlertTitle>
                {m.git_remote_auth_host_title({ machine: plan.machineName })}
              </AlertTitle>
              <AlertDescription className="break-words">
                {plan.authMethod === "ssh"
                  ? m.git_remote_auth_ssh_description()
                  : plan.storage?.kind === "file"
                    ? m.git_remote_auth_file_storage({
                        path: plan.storage.storagePath,
                      })
                    : plan.storage?.kind === "configured_helper"
                      ? m.git_remote_auth_configured_storage()
                      : unknown
                        ? m.git_remote_auth_outcome_unknown()
                        : m.git_remote_auth_plan_failed()}
              </AlertDescription>
            </Alert>
          )}
          {state.loading && !inspection && (
            <p className="text-sm text-muted-foreground">
              {m.git_remote_auth_plan_loading()}
            </p>
          )}
          {unknown && (
            <Alert variant="destructive">
              <AlertTriangle />
              <AlertDescription>
                {m.git_remote_auth_outcome_unknown()}
              </AlertDescription>
            </Alert>
          )}
          {isHttps && (
            <div className="flex min-w-0 flex-col gap-3">
              <div className="flex min-w-0 flex-col gap-1.5">
                <Label htmlFor="git-remote-auth-username">
                  {m.git_remote_auth_username_label()}
                </Label>
                <Input
                  id="git-remote-auth-username"
                  name="username"
                  required
                  disabled={busy}
                  autoComplete="off"
                />
              </div>

              <div className="flex min-w-0 flex-col gap-1.5">
                <Label htmlFor="git-remote-auth-token">
                  {m.git_remote_auth_token_label()}
                </Label>
                <Input
                  id="git-remote-auth-token"
                  name="password"
                  type="password"
                  required
                  disabled={busy}
                  autoComplete="off"
                  aria-invalid={!!error}
                />
                <p className="text-xs text-muted-foreground">
                  {m.git_remote_auth_token_hint()}
                </p>
              </div>
            </div>
          )}

          {(error || (!inspection && (state.error || !target))) && (
            <Alert variant="destructive">
              <AlertTriangle />
              <AlertDescription>
                {error || state.error || m.git_remote_auth_plan_failed()}
              </AlertDescription>
            </Alert>
          )}

          {challenge?.detail && (
            <details className="group min-w-0 text-xs text-muted-foreground">
              <summary className="cursor-pointer font-medium">
                {m.git_remote_auth_detail_label()}
              </summary>
              <pre className="mt-2 max-h-28 overflow-auto whitespace-pre-wrap break-words rounded-md border bg-background px-2 py-1">
                {challenge.detail}
              </pre>
            </details>
          )}

          <DialogFooter className="min-w-0">
            <Button
              type="button"
              variant="outline"
              disabled={busy}
              onClick={() => onOpenChange(false)}
            >
              {m.git_remote_auth_cancel()}
            </Button>
            {unknown && plan?.planId && (
              <Button
                type="button"
                disabled={busy}
                onClick={() => {
                  if (inspection) void inspection.check(plan.planId!);
                  else void state.check();
                }}
              >
                {m.git_remote_auth_check_outcome()}
              </Button>
            )}
            {isHttps && (
              <Button type="submit" disabled={busy}>
                {busy ? (
                  <RefreshCw
                    data-icon="inline-start"
                    className="animate-spin"
                  />
                ) : (
                  <KeyRound data-icon="inline-start" />
                )}
                {m.git_remote_auth_save_retry()}
              </Button>
            )}
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function remoteDisplayLabel(challenge: GitAuthChallenge | null): string {
  if (!challenge) return m.git_remote_auth_unknown_remote();
  if (challenge.repository && challenge.host) {
    return `${challenge.host}/${challenge.repository}`;
  }
  if (challenge.remoteUrl) return challenge.remoteUrl;
  if (challenge.host) return challenge.host;
  return m.git_remote_auth_unknown_remote();
}

function operationLabel(operation: GitAuthChallenge["operation"]): string {
  switch (operation) {
    case "clone":
      return m.git_remote_auth_operation_clone();
    case "first-push":
      return m.git_remote_auth_operation_first_push();
    case "fetch":
      return m.git_remote_auth_operation_fetch();
    case "lfs-diagnostics":
      return m.git_remote_auth_operation_lfs_diagnostics();
    case "lfs-fetch-pull":
      return m.git_remote_auth_operation_lfs_fetch_pull();
    case "sync":
      return m.git_remote_auth_operation_sync();
    case "unknown":
      return m.git_remote_auth_operation_unknown();
  }
}
