import { Button } from "@/components/ui/button";
import { cn } from "@/shared/lib/utils";
import { useTerminalPaneRuntime } from "@/features/terminal/hooks/use-terminal-pane-runtime";
import { useTerminalStore } from "@/features/terminal/hooks/use-terminal-store";
import type { TerminalTab } from "@/features/terminal/model/types";
import * as m from "@/paraglide/messages.js";
import { takePanelControl } from "../lib/panel-output";
import { TerminalDropOverlay } from "./terminal-drop-overlay";

interface TerminalPaneProps {
  tab: TerminalTab;
  active: boolean;
  panelOpen: boolean;
}

export function TerminalPane({ tab, active, panelOpen }: TerminalPaneProps) {
  const closeTab = useTerminalStore((state) => state.closeTab);
  const retry = useTerminalStore((state) => state.retryTabAttachment);
  const focusRequest = useTerminalStore((state) =>
    state.focusRequest?.tabId === tab.id ? state.focusRequest.seq : 0,
  );
  return (
    <AddressedTerminalPane
      tab={tab}
      active={active}
      panelOpen={panelOpen}
      focusRequest={focusRequest}
      onRetry={() => retry(tab.id)}
      onClose={() => closeTab(tab.id)}
      onTakeover={() =>
        tab.ptyId ? takePanelControl(tab.ptyId) : Promise.resolve()
      }
    />
  );
}

export function AddressedTerminalPane({
  tab,
  active,
  panelOpen,
  focusRequest,
  autoFocus,
  className,
  containerClassName,
  onRetry,
  onClose,
  onTakeover,
}: TerminalPaneProps & {
  focusRequest?: number;
  autoFocus?: boolean;
  className?: string;
  containerClassName?: string;
  onRetry(): Promise<unknown>;
  onClose(): Promise<unknown>;
  onTakeover?(): Promise<unknown>;
}) {
  const {
    containerRef,
    terminalVisible,
    dropOverlay,
    dropHandlers,
    connection,
  } = useTerminalPaneRuntime({
    tab,
    active,
    panelOpen,
    focusRequest,
    autoFocus,
    requiresAttachment: true,
  });

  const connected = connection?.phase === "connected";
  const readOnly = connected && !connection.writable;
  const retryable =
    connection?.phase === "unavailable" || connection?.phase === "detached";
  const showStatus =
    connection &&
    (readOnly ||
      connection.gap ||
      connection.phase === "connecting" ||
      connection.phase === "reconnecting" ||
      retryable ||
      connection.error ||
      tab.error);
  return (
    <div
      className={cn("absolute inset-0", active ? "block" : "hidden", className)}
    >
      {terminalVisible ? (
        <div
          className="relative flex h-full flex-col overflow-hidden"
          {...dropHandlers}
        >
          {showStatus && (
            <div className="flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b px-2 py-1 text-xs text-muted-foreground">
              <div role="status" className="min-w-0 flex-1">
                {connection.phase === "connecting" ||
                connection.phase === "reconnecting"
                  ? m.terminal_reconnecting()
                  : connection.phase === "detached"
                    ? m.terminal_detached()
                    : connection.phase === "unavailable"
                      ? m.terminal_connection_unavailable()
                      : readOnly
                        ? connection.owner
                          ? m.terminal_read_only_on_device({
                              device: connection.owner,
                            })
                          : m.terminal_control_available()
                        : null}
                {connection.gap && <div>{m.terminal_output_gap()}</div>}
                {(connection.error || tab.error) && (
                  <div>{connection.error || tab.error}</div>
                )}
              </div>
              {retryable && (
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => void onRetry()}
                >
                  {m.terminal_retry_attachment()}
                </Button>
              )}
              {readOnly && tab.ptyId && onTakeover && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={connection.takingOver}
                  onClick={() => void onTakeover()}
                >
                  {connection.takingOver
                    ? m.terminal_control_pending()
                    : m.terminal_take_control()}
                </Button>
              )}
            </div>
          )}
          <div
            ref={containerRef}
            className={cn(
              "min-h-0 flex-1 overflow-hidden px-2 py-1",
              containerClassName,
            )}
          />
          {(tab.status === "exited" || connection?.phase === "exited") && (
            <div className="pointer-events-none absolute right-3 bottom-2 rounded-md border bg-background/90 px-2 py-1 text-xs text-muted-foreground shadow-sm">
              {m.terminal_session_exited()}
            </div>
          )}
          <TerminalDropOverlay state={dropOverlay} />
        </div>
      ) : (
        <div className="flex h-full flex-col items-center justify-center gap-3 text-sm text-muted-foreground">
          <div className="max-w-xl text-center">
            {tab.status === "exited"
              ? m.terminal_session_exited()
              : connection?.phase === "connecting"
                ? m.terminal_reconnecting()
                : tab.error || m.terminal_spawn_error()}
          </div>
          {retryable && (
            <Button variant="outline" size="sm" onClick={() => void onRetry()}>
              {m.terminal_retry_attachment()}
            </Button>
          )}
          <Button variant="outline" size="sm" onClick={() => void onClose()}>
            {m.terminal_close_tab()}
          </Button>
        </div>
      )}
    </div>
  );
}
