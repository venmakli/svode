import { Bot, ChevronDown, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
} from "@/components/ui/dropdown-menu";
import { Skeleton } from "@/components/ui/skeleton";
import { PeekSheet } from "@/shared/ui/peek-sheet";
import { PeekIdentity, PeekTopBar } from "@/shared/ui/peek-top-bar";
import type {
  AgentAssignmentDto as Assignment,
  AgentSessionKeyDto,
} from "../api/chat";
import {
  useChildNavigation,
  useChildStop,
  useDuration,
} from "../hooks/use-delegation";
import { childName, childStatus } from "../model/delegation";
import { useSessionActivity } from "../hooks/use-session-activity";
import { ChatTimeline } from "./chat-timeline";
import { HistoryHeader } from "./history-header";
import * as m from "@/paraglide/messages.js";

export function ChildPeeks({ session }: { session: AgentSessionKeyDto }) {
  const navigation = useChildNavigation();
  if (!navigation) return null;
  return navigation.stack.map((layer, index) => {
    const row = navigation.rows.find((candidate) => candidate.id === layer.id);
    const title = row ? childName(row) : m.sessions_child_missing();
    const siblings = row
      ? Array.from(
          new Map(
            navigation.rows
              .filter(
                (other) =>
                  other.parent === row.parent && other.child !== row.child,
              )
              .map((other) => [other.child, other]),
          ).values(),
        )
      : [];
    return (
      <PeekSheet
        key={index}
        open
        title={title}
        onRequestClose={() => navigation.close(index)}
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          navigation.restore(layer);
        }}
      >
        <PeekTopBar
          identity={<PeekIdentity name={title} icon={<Bot />} />}
          onClose={() => navigation.close(index)}
          menu={
            siblings.length > 0 && (
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    size="icon-sm"
                    variant="ghost"
                    aria-label={m.sessions_child_switch()}
                  >
                    <ChevronDown />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="start" className="max-w-72">
                  <DropdownMenuGroup>
                    {siblings.map((other) => (
                      <DropdownMenuItem
                        key={other.id}
                        onSelect={() => navigation.switchTo(other)}
                      >
                        <span className="truncate">{childName(other)}</span>
                        <span className="ms-auto text-muted-foreground">
                          {childStatus(other)}
                        </span>
                      </DropdownMenuItem>
                    ))}
                  </DropdownMenuGroup>
                </DropdownMenuContent>
              </DropdownMenu>
            )
          }
        />
        {row ? (
          <ChildHistory
            key={row.id}
            session={session}
            row={row}
            available={navigation.available}
            onAnswer={navigation.answer}
          />
        ) : (
          <p className="px-6 text-sm">{m.sessions_child_missing()}</p>
        )}
      </PeekSheet>
    );
  });
}

function ChildHistory({
  session,
  row,
  available,
  onAnswer,
}: {
  session: AgentSessionKeyDto;
  row: Assignment;
  available: boolean;
  onAnswer: () => void;
}) {
  const scope = { ...session, assignment: row.id };
  const { snapshot, activity, error } = useSessionActivity(scope);
  const duration = useDuration([row]);
  const enabled = available && !!snapshot && !error;
  const { stop, cancellation } = useChildStop(session, row, enabled);
  return (
    <>
      {row.description && row.description !== childName(row) && (
        <p className="max-h-28 overflow-auto px-6 text-sm whitespace-pre-wrap wrap-anywhere">
          {row.description}
        </p>
      )}
      {snapshot && (
        <ChatTimeline
          session={scope}
          snapshot={snapshot}
          header={
            <HistoryHeader snapshot={snapshot} canOpenInTerminal={false} />
          }
        />
      )}
      {error ? (
        <div role="alert" className="flex items-center gap-2 px-6 py-3 text-sm">
          {m.sessions_chat_unavailable()}
          <Button
            size="sm"
            variant="outline"
            onClick={() => activity?.refresh()}
          >
            {m.sessions_chat_agent_retry()}
          </Button>
        </div>
      ) : (
        !snapshot && (
          <div
            aria-busy="true"
            aria-label={m.sessions_chat_history_loading()}
            className="flex flex-1 flex-col gap-3 p-6"
          >
            <Skeleton className="h-5 w-2/3" />
            <Skeleton className="h-12 w-full" />
          </div>
        )
      )}
      <div className="mt-auto flex flex-wrap items-center gap-2 px-6 pt-3">
        <span role="status" className="me-auto text-sm">
          {[childStatus({ ...row, cancellation }), duration]
            .filter(Boolean)
            .join(" · ")}
        </span>
        {row.waiting && available && (
          <Button size="sm" onClick={onAnswer}>
            {m.sessions_child_answer()}
          </Button>
        )}
        {row.canCancel && enabled && (
          <Button
            size="sm"
            variant="outline"
            disabled={!!cancellation}
            onClick={stop}
          >
            <Square data-icon="inline-start" />
            {m.sessions_child_stop()}
          </Button>
        )}
      </div>
    </>
  );
}
