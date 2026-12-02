import { useEffect, useRef, useState, type ReactNode } from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import type { SshUpdateWorkDto } from "../api/machine-api";

export function MachineUpdateWork({
  update,
  children,
  onRefresh,
  onConfirm,
  onClose,
  onConnect,
}: {
  update: SshUpdateWorkDto | null;
  children: ReactNode;
  onRefresh: () => void;
  onConfirm: (confirmation: string) => void;
  onClose: () => void;
  onConnect?: () => void;
}) {
  const [confirming, setConfirming] = useState(false);
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    if (confirming) heading.current?.focus();
  }, [confirming]);
  const canInterrupt = !!update?.updateConfirmation && update.work.length > 0;

  return (
    <div className="flex flex-col min-h-0 gap-4">
      <div className="overflow-y-auto min-h-0 grid gap-3">
        {children}
        <p className="text-sm">{m.settings_machines_update_waits()}</p>
        {confirming && canInterrupt && (
          <div className="grid gap-2">
            <h3 ref={heading} tabIndex={-1} className="font-medium text-sm">
              {m.settings_machines_interrupt_heading()}
            </h3>
            <p className="text-sm">
              {m.settings_machines_interrupt_description()}
            </p>
            <ul className="grid gap-2 text-sm min-w-0 list-disc ps-5">
              {update!.work.map((work) => (
                <li key={work.id} className="wrap-break-word">
                  {work.kind === "agent_turn" ? (
                    <>
                      {m.settings_machines_agent_work({ agent: work.agent })}
                      <span className="block text-muted-foreground">
                        {work.cwd}
                        {work.session && (
                          <span className="block">
                            {work.session.sessionId}
                          </span>
                        )}
                      </span>
                    </>
                  ) : (
                    <>
                      {work.operation}
                      <span className="block text-muted-foreground">
                        {work.address.scope === "host"
                          ? m.settings_machines_host()
                          : work.address.project.projectId}
                        {work.address.scope === "space" &&
                          work.address.spaceId && (
                            <span className="block">
                              {work.address.spaceId}
                            </span>
                          )}
                      </span>
                    </>
                  )}
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>
      <DialogFooter className="flex-wrap">
        {confirming && canInterrupt ? (
          <>
            <Button variant="outline" onClick={() => setConfirming(false)}>
              {m.settings_cancel()}
            </Button>
            <Button
              variant="destructive"
              onClick={() => onConfirm(update!.updateConfirmation!)}
            >
              {m.settings_machines_interrupt_action()}
            </Button>
          </>
        ) : (
          <>
            <Button variant="outline" onClick={onClose}>
              {m.settings_tools_close()}
            </Button>
            <Button variant="outline" onClick={onRefresh}>
              {m.settings_machines_check_work()}
            </Button>
            {onConnect && (
              <Button onClick={onConnect}>
                {m.settings_machines_connect()}
              </Button>
            )}
            {canInterrupt && (
              <Button
                variant={onConnect ? "outline" : "default"}
                onClick={() => setConfirming(true)}
              >
                {m.settings_machines_update_now()}
              </Button>
            )}
          </>
        )}
      </DialogFooter>
    </div>
  );
}
