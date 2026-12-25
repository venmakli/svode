import { History, Info, SquareTerminal } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Marker, MarkerContent, MarkerIcon } from "@/components/ui/marker";
import type { AgentSessionSnapshotDto } from "../api/chat";
import * as m from "@/paraglide/messages.js";

export function HistoryHeader({
  snapshot,
  onOpenInTerminal,
  canOpenInTerminal,
}: {
  snapshot: AgentSessionSnapshotDto;
  onOpenInTerminal?: (() => void) | null;
  canOpenInTerminal: boolean;
}) {
  const { history } = snapshot;
  if (history.truncatedItems) {
    return (
      <Marker variant="border">
        <MarkerIcon>
          <History />
        </MarkerIcon>
        <MarkerContent>
          {m.sessions_chat_history_truncated({
            count: history.truncatedItems,
          })}
        </MarkerContent>
        {onOpenInTerminal && (
          <Button
            variant="ghost"
            size="sm"
            className="ms-auto"
            disabled={!canOpenInTerminal}
            title={
              canOpenInTerminal
                ? undefined
                : m.sessions_chat_terminal_during_turn()
            }
            onClick={onOpenInTerminal}
          >
            <SquareTerminal data-icon="inline-start" />
            {m.sessions_action_open_in_terminal()}
          </Button>
        )}
      </Marker>
    );
  }
  if (
    history.available &&
    snapshot.items.length === 0 &&
    !snapshot.assignments?.length
  ) {
    return (
      <Marker variant="border">
        <MarkerIcon>
          <Info />
        </MarkerIcon>
        <MarkerContent>{m.sessions_chat_history_empty()}</MarkerContent>
      </Marker>
    );
  }
  if (!history.available && history.source === "none") {
    return (
      <Marker variant="border">
        <MarkerIcon>
          <Info />
        </MarkerIcon>
        <MarkerContent>{m.sessions_chat_history_not_provided()}</MarkerContent>
      </Marker>
    );
  }
  return null;
}
