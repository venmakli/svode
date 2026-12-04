import {
  useEffect,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import { GitRemoteAuthDialog, type GitCredentialPlanDto } from "@/features/git";
import { LoaderCircle } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { Progress } from "@/components/ui/progress";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  useSshInspection,
  type SshInspectionStep,
} from "../hooks/use-ssh-inspection";
import { MachineInspectionResult } from "./machine-inspection-result";
import { MachineInstallConsent } from "./machine-install-consent";
import { MachineOwnerProfile } from "./machine-owner-profile";
import { MachineProjectSelection } from "./machine-project-selection";
import type {
  SshSavedTarget,
  ProjectProvisionRequest,
} from "../api/machine-api";
import { MachineUpdateWork } from "./machine-update-work";
import { MachineControlStep } from "./machine-control-step";

function SshPrompt({
  prompt,
  address,
  onAnswer,
  onCancel,
}: {
  prompt: Extract<SshInspectionStep, { kind: "prompt" }>;
  address: string;
  onAnswer: (id: string, reply: string) => void;
  onCancel: () => void;
}) {
  const secret = useRef<HTMLInputElement>(null);
  const heading = useRef<HTMLParagraphElement>(null);

  useEffect(() => {
    if (prompt.promptKind === "secret") secret.current?.focus();
    else heading.current?.focus();
  }, [prompt.id, prompt.promptKind]);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (prompt.promptKind === "secret") {
      const input = secret.current;
      if (!input) return;
      const reply = input.value;
      input.value = "";
      onAnswer(prompt.id, reply);
    } else if (prompt.promptKind === "notice") {
      onAnswer(prompt.id, "");
    }
  }

  return (
    <form onSubmit={submit} className="flex min-h-0 flex-col gap-4">
      <div className="min-h-0 overflow-y-auto grid gap-3">
        <p className="text-sm text-muted-foreground wrap-break-word">
          {address}
        </p>
        <p
          ref={heading}
          tabIndex={-1}
          className="text-sm whitespace-pre-wrap wrap-break-word"
        >
          {prompt.text}
        </p>
        {prompt.promptKind === "secret" && (
          <div className="grid gap-2">
            <Label htmlFor="ssh-response">{m.settings_machines_reply()}</Label>
            <Input
              id="ssh-response"
              ref={secret}
              type="password"
              autoComplete="off"
            />
          </div>
        )}
      </div>
      <DialogFooter>
        <Button type="button" variant="outline" onClick={onCancel}>
          {m.settings_cancel()}
        </Button>
        {prompt.promptKind === "confirm" ? (
          <Button type="button" onClick={() => onAnswer(prompt.id, "yes")}>
            {m.settings_machines_confirm()}
          </Button>
        ) : (
          <Button type="submit">{m.settings_machines_continue()}</Button>
        )}
      </DialogFooter>
    </form>
  );
}

export function AddMachineDialog({
  trigger,
  open,
  onOpenChange,
  target,
  targetAddress,
  onProjectReady,
  returnFocus,
  initialProvision,
}: {
  trigger?: ReactNode;
  target?: SshSavedTarget;
  targetAddress?: string;
  onProjectReady?: (key: string) => Promise<boolean>;
  returnFocus?: () => void;
  initialProvision?: ProjectProvisionRequest;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const linkOnly = !!target && "linkOrigin" in target && !!target.linkOrigin;
  const editing = !!target && "changeAddress" in target && target.changeAddress;
  const intent =
    target && "machineIntent" in target ? target.machineIntent : undefined;
  const flow = useSshInspection(!target || editing ? targetAddress : undefined);

  const started = useRef(false);
  const submittedInitial = useRef(false);
  const [provisionDraft, setProvisionDraft] = useState<
    { machineId: string; request: ProjectProvisionRequest } | undefined
  >(undefined);
  const { action } = flow;
  useEffect(() => {
    if (
      initialProvision &&
      target &&
      "savedMachine" in target &&
      flow.step.kind === "projects" &&
      target.savedMachine === flow.step.machine.id &&
      flow.step.canProvision &&
      !flow.pendingAuth &&
      !submittedInitial.current
    ) {
      submittedInitial.current = true;
      void action({ kind: "provision_project", request: initialProvision });
    }
  }, [initialProvision, target, flow.step, flow.pendingAuth, action]);

  const opened = useRef<string | null>(null);
  const { start, reset, step } = flow;
  useEffect(() => {
    if (open && target && !editing && !started.current) {
      started.current = true;
      void start(target);
    }
    if (!open) {
      started.current = false;
      opened.current = null;
    }
  }, [open, target, editing, start]);

  useEffect(() => {
    if (step.kind === "recovered") {
      reset();
      onOpenChange(false);
      return;
    }
    if (step.kind !== "project_ready" || opened.current === step.key) return;
    opened.current = step.key;
    void onProjectReady?.(step.key).then(() => {
      reset();
      setProvisionDraft(undefined);
      onOpenChange(false);
    });
  }, [step, onProjectReady, onOpenChange, reset]);

  function changeOpen(next: boolean) {
    if (!next) {
      flow.reset();
      setProvisionDraft(undefined);
    }
    onOpenChange(next);
  }

  const close = () => changeOpen(false);
  const cancelItem = (
    <Button type="button" variant="outline" onClick={close}>
      {m.settings_cancel()}
    </Button>
  );

  const inspected = flow.step.kind === "inspected" ? flow.step : null;
  const result = inspected && (
    <>
      <MachineInspectionResult
        address={
          !target || editing ? flow.address : (targetAddress ?? flow.address)
        }
        report={inspected.report}
        supported={inspected.supported}
        changeAttempted={inspected.changeAttempted}
        clientTooOld={inspected.clientTooOld}
      />
      {inspected.notice && !inspected.offer && (
        <p
          role="alert"
          className="text-sm text-destructive wrap-break-word whitespace-pre-wrap"
        >
          {inspected.notice}
        </p>
      )}
    </>
  );

  const auth =
    step.kind === "provision_auth" || step.kind === "provision_auth_unconfirmed"
      ? step
      : step.kind === "projects" &&
          flow.pendingAuth?.machine.id === step.machine.id
        ? flow.pendingAuth
        : null;
  if (auth) {
    if (auth.request.kind !== "clone") return null;
    const known = auth.kind === "provision_auth";
    const plan: GitCredentialPlanDto = known
      ? auth.plan
      : {
          machineName: auth.machine.name,
          remoteUrl: auth.request.url,
          authMethod: "unknown",
          storage: null,
          planId: auth.planId,
        };
    return (
      <GitRemoteAuthDialog
        open={open}
        inspection={{
          plan,
          unknown: !known,
          save: (planId, credentials) =>
            flow.action({
              kind: "save_provision_credentials",
              submission: { planId, ...credentials },
            }),
          check: (planId) =>
            flow.action({
              kind: "check_provision_credentials",
              request: auth.request,
              planId,
            }),
        }}
        challenge={{
          operation: "clone",
          authMethod: plan.authMethod,
          remoteUrl: auth.request.url,
          host: null,
          repository: null,
          providerHint: null,
          detail: null,
        }}
        saving={false}
        error={known ? auth.notice : null}
        onOpenChange={(next) => {
          if (next) return;
          if (step.kind === "projects") flow.dismissPendingAuth();
          else void flow.action({ kind: "cancel_provision_credentials" });
        }}
        onSaveAndRetry={async () => {}}
      />
    );
  }

  return (
    <Dialog open={open} onOpenChange={changeOpen}>
      {trigger && <DialogTrigger asChild>{trigger}</DialogTrigger>}
      <DialogContent
        className="sm:max-w-[440px] max-h-[calc(100%-2rem)] flex flex-col"
        onCloseAutoFocus={(event) => {
          if (returnFocus) {
            event.preventDefault();
            returnFocus();
          }
        }}
      >
        <DialogHeader>
          <DialogTitle>
            {linkOnly
              ? m.project_copies_link()
              : editing
                ? m.settings_machines_change_address()
                : intent === "mode"
                  ? m.settings_machines_change_mode()
                  : intent === "stop"
                    ? m.settings_machines_stop()
                    : intent === "status"
                      ? m.settings_machines_check_status()
                      : target
                        ? m.settings_machines_connect()
                        : m.settings_machines_add()}
          </DialogTitle>
          <DialogDescription>
            {editing
              ? m.settings_machines_address_edit_description()
              : intent
                ? m.settings_machines_manage_description()
                : m.settings_machines_inspection_description()}
          </DialogDescription>
        </DialogHeader>
        {flow.step.kind === "address" || flow.step.kind === "failed" ? (
          <form
            onSubmit={(event) => {
              event.preventDefault();
              void flow.start(target);
            }}
            className="flex min-h-0 flex-col gap-4"
          >
            <div className="overflow-y-auto grid gap-2">
              <Label htmlFor="ssh-address">
                {m.settings_machines_ssh_address()}
              </Label>
              <Input
                id="ssh-address"
                value={
                  !target || editing
                    ? flow.address
                    : (targetAddress ?? flow.address)
                }
                readOnly={!!target && !editing}
                onChange={(event) => flow.setAddress(event.target.value)}
                placeholder="user@host"
                autoFocus
              />
              {flow.step.kind === "failed" && (
                <p
                  role="alert"
                  className="text-sm whitespace-pre-wrap wrap-break-word text-destructive"
                >
                  {flow.step.code === "SSH_NOT_FOUND"
                    ? m.settings_machines_no_ssh()
                    : flow.step.code === "SSH_INVALID_ADDRESS"
                      ? m.settings_machines_invalid_address()
                      : flow.step.code === "SSH_CLIENT_TOO_OLD"
                        ? m.runtime_connection_update_client()
                        : flow.step.code === "SSH_MACHINE_CHANGED"
                          ? m.settings_machines_changed()
                          : flow.step.message}
                </p>
              )}
            </div>
            <DialogFooter>
              {cancelItem}
              <Button
                type="submit"
                disabled={(!target || editing) && !flow.address.trim()}
              >
                {flow.step.kind === "failed"
                  ? m.app_retry()
                  : editing
                    ? m.settings_machines_confirm_address()
                    : m.settings_machines_connect()}
              </Button>
            </DialogFooter>
          </form>
        ) : flow.step.kind === "checking" ? (
          <>
            <div
              role="status"
              className="flex min-w-0 items-center gap-3 text-sm py-3"
            >
              <LoaderCircle className="size-4 shrink-0 animate-spin" />
              <span className="wrap-break-word">
                {flow.step.action === "install"
                  ? m.settings_machines_installing({
                      address:
                        !target || editing
                          ? flow.address
                          : (targetAddress ?? flow.address),
                    })
                  : flow.step.action === "connect"
                    ? m.settings_machines_starting({
                        address:
                          !target || editing
                            ? flow.address
                            : (targetAddress ?? flow.address),
                      })
                    : flow.step.action === "confirm_update"
                      ? m.settings_machines_updating({
                          address:
                            !target || editing
                              ? flow.address
                              : (targetAddress ?? flow.address),
                        })
                      : flow.step.action === "confirm_profile"
                        ? m.settings_machines_confirming_profile()
                        : flow.step.action === "select_project"
                          ? m.settings_machines_selecting_project()
                          : flow.step.action === "provision_project"
                            ? m.project_machine_running()
                            : flow.step.action === "check_provision"
                              ? m.project_machine_check_previous()
                              : m.settings_machines_checking({
                                  address:
                                    !target || editing
                                      ? flow.address
                                      : (targetAddress ?? flow.address),
                                })}
              </span>
            </div>
            {flow.step.action === "provision_project" ? (
              <>
                <p className="text-sm text-muted-foreground">
                  {m.project_machine_close_note()}
                </p>
                <DialogFooter>
                  <Button variant="outline" onClick={close}>
                    {m.settings_tools_close()}
                  </Button>
                </DialogFooter>
              </>
            ) : flow.step.action === "install" ||
              flow.step.action === "confirm_update" ? (
              <>
                <p className="text-sm text-muted-foreground">
                  {m.settings_machines_install_close_note()}
                </p>
                <DialogFooter>
                  <Button variant="outline" onClick={close}>
                    {m.settings_tools_close()}
                  </Button>
                </DialogFooter>
              </>
            ) : (
              <DialogFooter>{cancelItem}</DialogFooter>
            )}
          </>
        ) : flow.step.kind === "prompt" ? (
          <SshPrompt
            key={flow.step.id}
            prompt={flow.step}
            address={
              !target || editing
                ? flow.address
                : (targetAddress ?? flow.address)
            }
            onAnswer={(id, reply) => void flow.answer(id, reply)}
            onCancel={close}
          />
        ) : flow.step.kind === "profile" ? (
          <MachineOwnerProfile
            key={flow.step.viewId}
            machine={flow.step.machine.name}
            proposed={flow.step.proposed}
            notice={flow.step.notice}
            onConfirm={(profile) =>
              void flow.action({ kind: "confirm_profile", profile })
            }
            onCancel={close}
          />
        ) : flow.step.kind === "projects" ? (
          <MachineProjectSelection
            key={flow.step.viewId}
            step={flow.step}
            linkOnly={linkOnly}
            onOpenProject={(selection) =>
              void flow.action({ kind: "select_project", selection })
            }
            onClose={close}
            draft={
              provisionDraft?.machineId === flow.step.machine.id
                ? provisionDraft.request
                : initialProvision &&
                    target &&
                    "savedMachine" in target &&
                    target.savedMachine === flow.step.machine.id
                  ? initialProvision
                  : undefined
            }
            onProvision={(request) => {
              if (flow.step.kind !== "projects") return;
              setProvisionDraft({ machineId: flow.step.machine.id, request });
              void flow.action({ kind: "provision_project", request });
            }}
            onCheck={(key) =>
              void flow.action({ kind: "check_provision", key })
            }
            onForget={(key) =>
              void flow.action({ kind: "forget_provision", key })
            }
          />
        ) : flow.step.kind === "provision_progress" ? (
          <>
            <div role="status" className="grid gap-2">
              <p className="text-sm">{m.project_machine_running()}</p>
              <Progress
                value={flow.step.percent}
                aria-valuenow={flow.step.percent}
                aria-label={m.project_machine_running()}
              />
              <p className="text-sm text-muted-foreground wrap-break-word">
                {flow.step.phase} · {flow.step.percent}%
              </p>
            </div>
            <p className="text-sm text-muted-foreground">
              {m.project_machine_close_note()}
            </p>
            <DialogFooter>
              <Button variant="outline" onClick={close}>
                {m.settings_tools_close()}
              </Button>
            </DialogFooter>
          </>
        ) : flow.step.kind === "provision_connection_lost" ||
          flow.step.kind === "provision_auth_connection_lost" ? (
          <>
            <p role="alert" className="text-sm">
              {m.project_machine_lost()}
            </p>
            <DialogFooter>
              {cancelItem}
              <Button
                onClick={() =>
                  void flow.start({
                    savedMachine:
                      flow.step.kind === "provision_connection_lost" ||
                      flow.step.kind === "provision_auth_connection_lost"
                        ? flow.step.machine.id
                        : "",
                  })
                }
              >
                {m.project_machine_reconnect_check()}
              </Button>
            </DialogFooter>
          </>
        ) : flow.step.kind === "manage_machine" ? (
          <MachineControlStep
            step={flow.step}
            onAction={(action) => void flow.action(action)}
            onClose={close}
          />
        ) : flow.step.kind === "machine_control_finished" ? (
          <>
            <p role="status" className="text-sm">
              {flow.step.result === "stop_requested"
                ? m.settings_machines_stop_requested()
                : m.settings_machines_mode_changed()}
            </p>
            <DialogFooter>
              <Button onClick={close}>{m.settings_tools_close()}</Button>
            </DialogFooter>
          </>
        ) : flow.step.kind === "project_ready" ? (
          <p role="status">{m.settings_machines_open_project()}</p>
        ) : flow.step.kind === "recovered" ? (
          <p role="status">{m.runtime_connection_connected()}</p>
        ) : flow.step.kind === "provision_auth" ||
          flow.step.kind === "provision_auth_unconfirmed" ? null : flow.step
            .offer ? (
          <MachineInstallConsent
            key={flow.step.viewId}
            offer={flow.step.offer}
            version={flow.step.clientVersion}
            notice={flow.step.notice}
            onApprove={(archive) =>
              void flow.action({ kind: "install", archive })
            }
            onCancel={close}
          >
            {result}
          </MachineInstallConsent>
        ) : flow.step.pendingUpdate ? (
          <MachineUpdateWork
            key={flow.step.viewId}
            update={flow.step.update}
            onRefresh={() => void flow.action({ kind: "update_status" })}
            onConfirm={(confirmation) =>
              void flow.action({ kind: "confirm_update", confirmation })
            }
            onClose={close}
            onConnect={
              flow.step.canConnect
                ? () => void flow.action({ kind: "connect" })
                : undefined
            }
          >
            {result}
          </MachineUpdateWork>
        ) : (
          <>
            <div className="min-h-0 overflow-y-auto grid gap-4">{result}</div>
            <DialogFooter>
              {target ? (
                cancelItem
              ) : (
                <Button type="button" variant="outline" onClick={flow.edit}>
                  {m.settings_machines_change_address()}
                </Button>
              )}
              {flow.step.canConnect ? (
                <Button onClick={() => void flow.action({ kind: "connect" })}>
                  {m.settings_machines_connect()}
                </Button>
              ) : flow.step.report.installation.state === "unknown" &&
                flow.step.supported ? (
                <Button
                  type="button"
                  onClick={() => void flow.action({ kind: "refresh" })}
                >
                  {m.app_retry()}
                </Button>
              ) : (
                <Button type="button" onClick={close}>
                  {m.settings_tools_close()}
                </Button>
              )}
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
