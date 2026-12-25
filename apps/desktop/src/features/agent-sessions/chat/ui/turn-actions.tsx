import { useRef } from "react";
import { ChevronDown } from "lucide-react";
import { Button } from "@/components/ui/button";
import { ButtonGroup } from "@/components/ui/button-group";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuShortcut,
} from "@/components/ui/dropdown-menu";
import * as m from "@/paraglide/messages.js";
import { isMacKeyboardPlatform } from "@/shared/lib/keyboard-shortcuts";
import type { SessionQueue } from "../hooks/use-session-queue";

export function TurnActions({
  action,
  focus,
}: {
  action: NonNullable<SessionQueue["during"]>;
  focus: () => void;
}) {
  const returnFocus = useRef(false);
  const steer = action.primary === "steer";
  const shortcut = isMacKeyboardPlatform() ? "⌘↵" : "Ctrl+Enter";
  return (
    <ButtonGroup aria-label={m.sessions_queue_menu()}>
      <Button
        size="sm"
        disabled={!action.enabled}
        aria-keyshortcuts={
          steer
            ? "Enter"
            : isMacKeyboardPlatform()
              ? "Enter Meta+Enter"
              : "Enter Control+Enter"
        }
        onClick={() => {
          focus();
          action.send(action.primary);
        }}
      >
        {steer ? m.sessions_queue_steer() : m.sessions_queue_enqueue()}
      </Button>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            size="icon-sm"
            disabled={!action.enabled}
            aria-label={m.sessions_queue_menu()}
          >
            <ChevronDown />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="end"
          side="top"
          onEscapeKeyDown={() => {
            returnFocus.current = true;
          }}
          onCloseAutoFocus={(event) => {
            if (returnFocus.current) {
              returnFocus.current = false;
              event.preventDefault();
              focus();
            }
          }}
        >
          {steer && (
            <>
              <DropdownMenuItem
                onSelect={() => {
                  returnFocus.current = true;
                  action.send("enqueue");
                }}
                aria-keyshortcuts={
                  isMacKeyboardPlatform() ? "Meta+Enter" : "Control+Enter"
                }
              >
                {m.sessions_queue_enqueue()}
                <DropdownMenuShortcut>{shortcut}</DropdownMenuShortcut>
              </DropdownMenuItem>
              <DropdownMenuSeparator />
            </>
          )}
          <DropdownMenuItem
            variant="destructive"
            onSelect={() => {
              returnFocus.current = true;
              action.send("replace");
            }}
          >
            {m.sessions_queue_replace()}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </ButtonGroup>
  );
}
