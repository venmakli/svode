import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible";
import { LocalMachineUpdate } from "@/features/settings";
import type { LocalHomeConnectionError } from "@/platform/runtime/local-home-error";
import * as m from "@/paraglide/messages.js";

export function LocalRuntimeStartup({
  failure,
  checking,
  retry,
}: {
  failure: LocalHomeConnectionError;
  checking: boolean;
  retry: () => Promise<void>;
}) {
  const title = useRef<HTMLHeadingElement>(null);
  const [timedOut, setTimedOut] = useState(false);
  const restarting = failure.state === "updating_restarting";
  const waiting = failure.state === "update_waiting_incompatible";
  const automatic = restarting && !timedOut;
  useEffect(() => {
    title.current?.focus();
    if (!automatic) return;
    const timeout = setTimeout(() => setTimedOut(true), 15000);
    return () => clearTimeout(timeout);
  }, [automatic, failure.state]);
  useEffect(() => {
    if (!automatic || checking) return;
    const attempt = setTimeout(() => void retry(), 1000);
    return () => clearTimeout(attempt);
  }, [automatic, checking, failure, retry]);

  const heading = {
    unavailable: m.settings_providers_runtime_unavailable_title,
    legacy_migration_required: m.local_runtime_migration,
    first_open_incomplete: m.local_runtime_incomplete,
    downgrade_refused: m.local_runtime_downgrade,
    install_source_unverified: m.local_runtime_unverified,
    startup_timeout: m.local_startup_timeout,
    startup_exited: m.local_startup_exited,
    startup_unknown: m.local_startup_unknown,
    recovery_failed: m.local_runtime_recovery,
    updating_restarting: automatic
      ? m.local_runtime_restarting
      : m.settings_providers_runtime_unavailable_title,
    update_waiting_incompatible: m.local_runtime_waiting,
  }[failure.state];
  const retryable =
    failure.state !== "legacy_migration_required" &&
    failure.state !== "downgrade_refused";
  return (
    <main className="flex h-screen w-full flex-col overflow-y-auto bg-background p-6">
      <div className="mx-auto my-auto flex w-full max-w-sm flex-col gap-3 text-center wrap-break-word">
        <h1
          className="text-lg font-semibold outline-none"
          tabIndex={-1}
          ref={title}
          aria-live="polite"
        >
          {heading()}
        </h1>
        {!automatic && (
          <>
            <p className="text-sm text-muted-foreground" role="status">
              {failure.message}
            </p>
            {waiting && !checking && (
              <LocalMachineUpdate
                showInventory
                onUpdated={() => void retry()}
              />
            )}
            {retryable && (
              <Button
                className="self-center"
                variant={waiting ? "outline" : "default"}
                disabled={checking}
                onClick={() => {
                  setTimedOut(false);
                  void retry();
                }}
              >
                {checking
                  ? m.settings_machines_checking_status()
                  : m.app_retry()}
              </Button>
            )}
            {failure.diagnostic && (
              <Collapsible>
                <CollapsibleTrigger asChild>
                  <Button variant="link" size="sm">
                    {m.local_runtime_details()}
                  </Button>
                </CollapsibleTrigger>
                <CollapsibleContent>
                  <pre
                    className="mt-2 max-h-44 overflow-y-auto whitespace-pre-wrap rounded-md bg-muted p-3 text-left text-xs [overflow-wrap:anywhere]"
                    tabIndex={0}
                  >
                    {failure.diagnostic}
                  </pre>
                </CollapsibleContent>
              </Collapsible>
            )}
          </>
        )}
      </div>
    </main>
  );
}
