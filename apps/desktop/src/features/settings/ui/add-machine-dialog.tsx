import { useEffect, useRef, type FormEvent, type ReactNode } from "react";
import { LoaderCircle } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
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
import { MachineUpdateWork } from "./machine-update-work";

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
}: {
  trigger: ReactNode;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const flow = useSshInspection();

  function changeOpen(next: boolean) {
    if (!next) flow.reset();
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
        address={flow.address}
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

  return (
    <Dialog open={open} onOpenChange={changeOpen}>
      <DialogTrigger asChild>{trigger}</DialogTrigger>
      <DialogContent className="sm:max-w-[440px] max-h-[calc(100%-2rem)] flex flex-col">
        <DialogHeader>
          <DialogTitle>{m.settings_machines_add()}</DialogTitle>
          <DialogDescription>
            {m.settings_machines_inspection_description()}
          </DialogDescription>
        </DialogHeader>
        {flow.step.kind === "address" || flow.step.kind === "failed" ? (
          <form
            onSubmit={(event) => {
              event.preventDefault();
              void flow.start();
            }}
            className="flex min-h-0 flex-col gap-4"
          >
            <div className="overflow-y-auto grid gap-2">
              <Label htmlFor="ssh-address">
                {m.settings_machines_ssh_address()}
              </Label>
              <Input
                id="ssh-address"
                value={flow.address}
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
                      : flow.step.message}
                </p>
              )}
            </div>
            <DialogFooter>
              {cancelItem}
              <Button type="submit" disabled={!flow.address.trim()}>
                {flow.step.kind === "failed"
                  ? m.app_retry()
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
                  ? m.settings_machines_installing({ address: flow.address })
                  : flow.step.action === "confirm_update"
                    ? m.settings_machines_updating({ address: flow.address })
                    : m.settings_machines_checking({ address: flow.address })}
              </span>
            </div>
            {flow.step.action === "install" ||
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
            address={flow.address}
            onAnswer={(id, reply) => void flow.answer(id, reply)}
            onCancel={close}
          />
        ) : flow.step.offer ? (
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
          >
            {result}
          </MachineUpdateWork>
        ) : (
          <>
            <div className="min-h-0 overflow-y-auto grid gap-4">{result}</div>
            <DialogFooter>
              <Button type="button" variant="outline" onClick={flow.edit}>
                {m.settings_machines_change_address()}
              </Button>
              {flow.step.report.installation.state === "unknown" &&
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
