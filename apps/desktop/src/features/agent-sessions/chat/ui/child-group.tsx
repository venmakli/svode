import {
  ChevronRight,
  CircleAlert,
  CircleCheck,
  CircleDashed,
  CirclePause,
  LoaderCircle,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible";
import { cn } from "@/shared/lib/utils";
import type {
  AgentAssignmentDto as Assignment,
  AgentActivityItemDto,
  AgentSessionKeyDto,
} from "../api/chat";
import { useChildNavigation, useDuration } from "../hooks/use-delegation";
import {
  childName,
  childStatus,
  outcome,
  waiting,
  active,
} from "../model/delegation";
import { ChatMessage } from "./chat-message";
import * as m from "@/paraglide/messages.js";

export function ChildIndicator({ row }: { row: Assignment }) {
  const Icon = waiting(row)
    ? CirclePause
    : row.state === "running"
      ? LoaderCircle
      : outcome(row) === "error"
        ? CircleAlert
        : outcome(row) === "end_turn"
          ? CircleCheck
          : CircleDashed;
  return (
    <Icon
      aria-hidden
      data-icon="inline-start"
      className={cn(
        Icon === LoaderCircle && "animate-spin",
        Icon === CircleAlert && "text-destructive",
      )}
    />
  );
}

function ChildRow({ row }: { row: Assignment }) {
  const navigation = useChildNavigation();
  const duration = useDuration([row]);
  return (
    <li>
      <Button
        variant="ghost"
        className="h-auto w-full justify-start py-2 text-start whitespace-normal"
        onClick={(event) => navigation?.open(row, event.currentTarget)}
      >
        <ChildIndicator row={row} />
        <span className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="flex flex-wrap items-baseline gap-x-2">
            <span className="min-w-0 flex-auto truncate" title={childName(row)}>
              {childName(row)}
            </span>
            <span
              className={cn(
                "text-xs text-muted-foreground",
                outcome(row) === "error" && "text-destructive",
              )}
            >
              {[childStatus(row), duration].filter(Boolean).join(" · ")}
            </span>
          </span>
          {row.title && row.description && (
            <span
              className="truncate text-xs font-normal text-muted-foreground"
              title={row.description}
            >
              {row.description}
            </span>
          )}
          {active(row) && row.lastAction && (
            <span
              className="truncate text-xs font-normal text-muted-foreground"
              title={row.lastAction}
            >
              {row.lastAction}
            </span>
          )}
          {outcome(row) === "end_turn" && row.preview && (
            <span className="line-clamp-2 font-normal whitespace-pre-wrap wrap-anywhere">
              {row.preview}
            </span>
          )}
        </span>
        <ChevronRight data-icon="inline-end" />
      </Button>
    </li>
  );
}

export function ChildGroup({
  rows,
  open,
  onOpenChange,
}: {
  rows: Assignment[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const duration = useDuration(rows);
  const failed = rows.some((row) => outcome(row) === "error");
  const done = rows.filter((row) => outcome(row) != null).length;
  return (
    <Collapsible open={open} onOpenChange={onOpenChange}>
      <CollapsibleTrigger asChild>
        <Button
          variant="ghost"
          size="sm"
          className="group h-auto max-w-full flex-wrap justify-start whitespace-normal"
        >
          <ChevronRight
            data-icon="inline-start"
            className="group-data-[state=open]:rotate-90"
          />
          {m.sessions_child_group({ done, total: rows.length })}
          {duration && (
            <span className="text-muted-foreground">{duration}</span>
          )}
          {failed && (
            <span className="text-destructive">
              {m.sessions_status_error()}
            </span>
          )}
        </Button>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <ul className="ms-3 border-s ps-1">
          {rows.map((row) => (
            <ChildRow key={row.id} row={row} />
          ))}
        </ul>
      </CollapsibleContent>
    </Collapsible>
  );
}

export function ToolChildren({ ids }: { ids?: string[] }) {
  const navigation = useChildNavigation();
  return ids?.map((id) => {
    const row = navigation?.rows
      .slice()
      .reverse()
      .find((child) => child.child === id);
    return (
      row && (
        <Button
          key={id}
          size="xs"
          variant="link"
          onClick={(event) => navigation?.open(row, event.currentTarget)}
        >
          {childName(row)}
        </Button>
      )
    );
  });
}

export function DirectedMessage({
  session,
  item,
}: {
  session: AgentSessionKeyDto;
  item: Extract<AgentActivityItemDto, { kind: "directed" }>;
}) {
  const navigation = useChildNavigation();
  const label = (id: string | null) => {
    if (id === session.sessionId) return m.sessions_child_parent();
    const row = navigation?.rows.find((row) => row.child === id);
    return row ? childName(row) : null;
  };
  return (
    <div className="flex flex-col gap-1">
      <span className="text-xs text-muted-foreground">
        {[label(item.sender), label(item.recipient)]
          .filter(Boolean)
          .join(" → ") || m.sessions_child_directed()}
      </span>
      <ChatMessage
        session={session}
        item={{ ...item, kind: "agent_message" }}
        date={null}
        interrupted={false}
        streaming={false}
      />
    </div>
  );
}
