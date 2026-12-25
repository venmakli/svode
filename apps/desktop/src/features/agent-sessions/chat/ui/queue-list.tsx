import { useRef, useState, useEffect } from "react";
import { ChevronRight, Ellipsis, Paperclip } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Collapsible,
  CollapsibleTrigger,
  CollapsibleContent,
} from "@/components/ui/collapsible";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu";
import * as m from "@/paraglide/messages.js";
import { takeEscape } from "@/shared/lib/escape-key";
import { isKeyTaken } from "../../lib/session-content";
import type { QueueRow } from "@/platform/agent-runtime/agent-queue";
import type { AgentSessionCommandDto } from "../api/chat";
import type { SessionQueue } from "../hooks/use-session-queue";
import { queueParts, queueReason } from "../model/queue";
import { QueueEditor } from "./composer";

interface Props {
  queue: SessionQueue;
  commands: AgentSessionCommandDto[];
}

export function QueueList({ queue, commands }: Props) {
  const { data } = queue;
  if (!data?.rows.length) return null;
  const blocked = data.rows.some((row) => row.uncertain);
  return (
    <Collapsible defaultOpen className="flex min-h-0 flex-col gap-1">
      <div className="flex flex-wrap items-center justify-between gap-1">
        <CollapsibleTrigger asChild>
          <Button size="xs" variant="ghost" className="group">
            <ChevronRight
              data-icon="inline-start"
              className="group-data-[state=open]:rotate-90"
            />
            {m.sessions_queue_count({ count: data.rows.length })}
          </Button>
        </CollapsibleTrigger>
        {data.paused && (
          <Button
            size="xs"
            variant="outline"
            disabled={!queue.enabled || blocked}
            onClick={() =>
              void queue.perform({ kind: "resume", revision: data.revision })
            }
          >
            {m.sessions_queue_resume()}
          </Button>
        )}
      </div>
      {data.paused && (
        <p role="status" className="px-1 text-xs text-muted-foreground">
          {m.sessions_queue_paused()} · {queueReason(data.paused)}
        </p>
      )}
      <CollapsibleContent
        forceMount={data.rows.some(queue.editing) || undefined}
        className="data-[state=closed]:hidden max-h-[min(25vh,14rem)] overflow-y-auto overscroll-contain"
      >
        <ol className="flex flex-col gap-1">
          {data.rows.map((row, index) => (
            <QueueItem
              key={row.id}
              queue={queue}
              row={row}
              number={index + 1}
              commands={commands}
            />
          ))}
        </ol>
      </CollapsibleContent>
    </Collapsible>
  );
}

function QueueItem({
  queue,
  row,
  number,
  commands,
}: Props & { row: QueueRow; number: number }) {
  const ref = { row: row.id, version: row.version };
  const trigger = useRef<HTMLButtonElement>(null);
  const [takeFocus, setTakeFocus] = useState(false);
  const editing = queue.editing(row);
  const returning = useRef(false);
  useEffect(() => {
    if (!editing && returning.current && queue.enabled) {
      returning.current = false;
      if (document.activeElement === document.body) trigger.current?.focus();
    }
  }, [editing, queue.enabled]);
  const action =
    queue.mode === "prompt"
      ? m.sessions_queue_now()
      : queue.mode === "steer"
        ? m.sessions_queue_steer()
        : m.sessions_queue_replace();
  const status = row.sending
    ? m.sessions_chat_sending()
    : row.editing
      ? m.sessions_queue_editing()
      : row.uncertain
        ? m.sessions_queue_unconfirmed()
        : m.sessions_queue_waiting();
  const cancel = () => {
    returning.current = true;
    void queue.perform({ kind: "cancel_edit", ...ref });
  };
  const preview = row.message.parts
    .filter((p) => p.type === "text")
    .map((p) => p.text)
    .join(" ");
  const attachments = row.message.parts
    .filter((p) => p.type !== "text")
    .map((p) => p.name)
    .join(", ");
  return (
    <li
      className="flex min-w-0 items-center gap-2 px-1 text-xs"
      aria-label={m.sessions_queue_row({ number })}
      onKeyDown={(event) => {
        if (event.key !== "Escape" || isKeyTaken(event.nativeEvent)) return;
        takeEscape(event.nativeEvent);
        if (editing && queue.enabled) cancel();
      }}
    >
      {editing ? (
        <QueueEditor
          parts={queueParts(row)}
          commands={commands}
          disabled={!queue.enabled}
          takeFocus={takeFocus}
          onCancel={cancel}
          onSave={(parts) => {
            returning.current = true;
            queue.save(row, parts);
          }}
        />
      ) : (
        <>
          <div className="min-w-0 flex-1">
            {preview && <p className="truncate">{preview}</p>}
            {attachments && (
              <p className="flex items-center gap-1 text-muted-foreground">
                <Paperclip className="size-3 shrink-0" />
                <span className="truncate">{attachments}</span>
              </p>
            )}
            <p className="text-muted-foreground">{status}</p>
          </div>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                ref={trigger}
                aria-label={m.sessions_queue_actions() + " · " + number}
                disabled={!queue.enabled || row.sending || row.editing}
                variant="ghost"
                size="icon-sm"
              >
                <Ellipsis />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent side="top" align="end">
              {!row.uncertain && (
                <DropdownMenuItem
                  onSelect={() => {
                    setTakeFocus(true);
                    void queue.perform({ kind: "edit", ...ref });
                  }}
                >
                  {m.sessions_queue_edit()}
                </DropdownMenuItem>
              )}
              {queue.mode === "replace" && !row.uncertain && (
                <DropdownMenuSeparator />
              )}
              <DropdownMenuItem
                className="max-w-64 whitespace-normal"
                variant={queue.mode === "replace" ? "destructive" : "default"}
                onSelect={() =>
                  void queue.perform({
                    kind: "send",
                    mode: queue.mode,
                    source: {
                      kind: "row",
                      ...ref,
                      confirmDuplicate: row.uncertain,
                    },
                  })
                }
              >
                {row.uncertain
                  ? action + " · " + m.sessions_queue_retry()
                  : action}
              </DropdownMenuItem>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                variant="destructive"
                onSelect={() => void queue.perform({ kind: "remove", ...ref })}
              >
                {m.sessions_queue_remove()}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </>
      )}
    </li>
  );
}
