import { DiagramOpenerContext, useDiagramOpener } from "../hooks/use-media-opener";
import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  AlertCircle,
  Brain,
  ChevronRight,
  CircleCheck,
  CircleDashed,
  CircleSlash,
  FileText,
  Globe,
  ListChecks,
  Loader2,
  MoveRight,
  Pencil,
  Search,
  SquareTerminal,
  Trash2,
  TriangleAlert,
  Wrench,
} from "lucide-react";
import {
  Trace,
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceDescription,
  TraceIcon,
  TraceLine,
  TraceTitle,
} from "@/components/ui/trace";
import { Marker, MarkerContent, MarkerIcon } from "@/components/ui/marker";
import {
  MessageScroller,
  MessageScrollerButton,
  MessageScrollerContent,
  MessageScrollerItem,
  MessageScrollerProvider,
  MessageScrollerViewport,
  useMessageScroller,
} from "@/components/ui/message-scroller";
import { cn } from "@/shared/lib/utils";
import type {
  AgentActivityItemDto,
  AgentSessionKeyDto,
  AgentSessionSnapshotDto,
  AgentSessionStatusDto,
} from "../api/chat";
import { useItemDetail } from "../hooks/use-item-detail";
import { useLiveEdgeMarker } from "../hooks/use-live-edge-marker";
import { useMessageCalendar } from "../hooks/use-message-calendar";
import { RevealedImagesProvider } from "../hooks/use-revealed-images";
import { useChildNavigation } from "../hooks/use-delegation";
import { ChildGroup, DirectedMessage, ToolChildren } from "./child-group";
import { ChatMessage } from "./chat-message";
import { ChatMediaView } from "./chat-media";
import {
  changedFilesKey,
  isExpanded,
  isSummaryExpanded,
  summaryKey,
  type ManualExpansion,
} from "../model/expansion";
import { turnChanges } from "../model/changed-files";
import { useSessionWorkPublisher } from "../hooks/use-session-work";
import { chatMediaOf, turnCreatedMediaCount } from "../model/media";
import type { MessageDate, VisibleEntry } from "../model/message-dates";
import {
  answerInterrupted,
  projectTimeline,
  type InteractionRecord,
  type NoticeItem,
  type OutcomeItem,
  type TimelineEntry,
  type TimelineTurn,
  type ToolRow,
} from "../model/timeline";
import { formatDuration } from "../model/format";
import { detailText, ItemDetail } from "./item-detail";
import { LiveTurnEnd, LiveTurnMarker } from "./live-turn-marker";
import { TurnChangedFiles } from "./turn-changed-files";
import { TurnGallery } from "./turn-gallery";
import { TurnWebPreviews } from "./turn-web-previews";
import { TurnRail } from "./turn-rail";
import * as m from "@/paraglide/messages.js";

/**
 * The session timeline (Stage 10 `04`): turns of the runtime snapshot with
 * the user's messages and the agent's narrative as the main text, tool
 * calls as compact rows with detail on request, finished turns folded into
 * a summary row. One scroll owner follows the end only while the user is
 * there.
 */
export function ChatTimeline(props: ChatTimelineProps) {
  const { agent, namespace, sessionId, projectPath, lease } = props.session;
  const owner = JSON.stringify([projectPath, lease, agent, namespace, sessionId]);
  const viewport = useRef<HTMLDivElement>(null);
  const expand = useDiagramOpener(owner, viewport);
  return (
    // External images shown stay shown while the timeline is open (`08` R3).
    <RevealedImagesProvider owner={owner}>
      <DiagramOpenerContext.Provider value={expand}>
        <TimelineView {...props} viewport={viewport} />
      </DiagramOpenerContext.Provider>
    </RevealedImagesProvider>
  );
}

interface ChatTimelineProps {
  session: AgentSessionKeyDto;
  /** Catalogue id of a session whose work the window's "Changes" show. */
  workOwner?: string | null;
  snapshot: AgentSessionSnapshotDto;
  /** The session status of the catalogue; a failure marks the last turn. */
  status?: AgentSessionStatusDto | null;
  /** History state shown above the first turn. */
  header?: ReactNode;
}

function TimelineView({
  viewport,
  session,
  workOwner = null,
  snapshot,
  status = null,
  header,
}: ChatTimelineProps & { viewport: React.RefObject<HTMLDivElement | null> }) {
  const [manual, setManual] = useState<ManualExpansion>({});
  const toggle = (id: string, open: boolean) =>
    setManual((current) => ({ ...current, [id]: open }));
  const navigation = useChildNavigation();
  const parent = session.assignment
    ? navigation?.rows.find((row) => row.id === session.assignment)?.child
    : session.sessionId;
  const turns = projectTimeline(
    snapshot,
    status,
    navigation?.rows.filter((row) => row.parent === parent),
    Boolean(session.assignment),
  );
  useSessionWorkPublisher(workOwner, turns);
  const marker = useLiveEdgeMarker(snapshot);
  const visibleTurns = useMessageCalendar();

  return (
    <MessageScrollerProvider autoScroll defaultScrollPosition="end">
      <MessageScroller className="@container min-h-0 flex-1">
        <MessageScrollerViewport
          ref={viewport}
          tabIndex={-1}
          aria-label={m.sessions_chat_timeline_label()}
          // The scrollbar's room on both edges keeps the column centred, in
          // line with the composer, whether or not the history scrolls.
          className="px-6 [scrollbar-gutter:stable_both-edges]"
        >
          <MessageScrollerContent className="mx-auto w-full max-w-3xl gap-4 py-4">
            {header}
            {visibleTurns(turns, manual).map(({ turn, entries }) => (
              <TurnView
                key={turn.id}
                session={session}
                turn={turn}
                entries={entries}
                manual={manual}
                onToggle={toggle}
              />
            ))}
            {marker && (
              // The live edge: always the last row, rendered even offscreen.
              <MessageScrollerItem
                key={`live:${marker.turnId}`}
                className="[content-visibility:visible]"
              >
                <LiveTurnMarker
                  session={session}
                  turnId={marker.turnId}
                  caption={marker.caption}
                />
              </MessageScrollerItem>
            )}
          </MessageScrollerContent>
        </MessageScrollerViewport>
        <MessageScrollerButton aria-label={m.sessions_chat_scroll_to_end()} />
        {session.assignment &&
          turns.some((turn) => turn.id === session.assignment) && (
            <AssignmentAnchor id={session.assignment} />
          )}
        <TurnRail turns={turns} hiddenTurns={snapshot.history.truncatedTurns} />
        <LiveTurnEnd live={marker !== null} />
      </MessageScroller>
    </MessageScrollerProvider>
  );
}

function AssignmentAnchor({ id }: { id: string }) {
  const { scrollToMessage } = useMessageScroller();
  const aligned = useRef(false);
  useEffect(() => {
    if (aligned.current) return;
    const frame = window.requestAnimationFrame(() => {
      scrollToMessage(id, { align: "start" });
      aligned.current = true;
    });
    return () => window.cancelAnimationFrame(frame);
  }, [id, scrollToMessage]);
  return null;
}

function TurnView({
  session,
  turn,
  entries,
  manual,
  onToggle,
}: {
  session: AgentSessionKeyDto;
  turn: TimelineTurn;
  entries: VisibleEntry[];
  manual: ManualExpansion;
  onToggle: (id: string, open: boolean) => void;
}) {
  const summary = turn.summary;
  const summaryRow =
    summary && summary.count > 0 ? (
      <MessageScrollerItem key={summaryKey(turn)}>
        <TurnSummaryRow
          count={summary.count}
          durationMs={summary.durationMs}
          open={isSummaryExpanded(manual, turn)}
          onOpenChange={(open) => onToggle(summaryKey(turn), open)}
        />
      </MessageScrollerItem>
    ) : null;
  // The gallery of created media, «Веб-превью» of its HTML files, then the
  // changed files end the turn, folded or open: after the agent's last
  // message and whatever followed it (`08` R2, DF-180 R4, Stage 11 `06`).
  const galleryRow =
    !turn.live && turnCreatedMediaCount(turn) > 0 ? (
      <TurnGallery key={`gallery:${turn.id}`} session={session} turn={turn} />
    ) : null;
  const changes = turnChanges(turn);
  const webPreviewsRow =
    changes && changes.files.length > 0 ? (
      <TurnWebPreviews
        key={`web-previews:${turn.id}`}
        changes={changes}
        session={session}
      />
    ) : null;
  const changesRow = changes ? (
    <MessageScrollerItem key={changedFilesKey(turn)}>
      <TurnChangedFiles
        session={session}
        changes={changes}
        open={manual[changedFilesKey(turn)] ?? false}
        onOpenChange={(open) => onToggle(changedFilesKey(turn), open)}
      />
    </MessageScrollerItem>
  ) : null;
  const rows: ReactNode[] = [];
  if (session.assignment)
    rows.push(
      <MessageScrollerItem key={"assignment:" + turn.id} messageId={turn.id}>
        <Marker variant="separator">
          <MarkerContent>
            <AssignmentLabel id={turn.id} />
          </MarkerContent>
        </Marker>
      </MessageScrollerItem>,
    );
  if (summary && summary.afterId === null) rows.push(summaryRow);
  for (const { entry, date } of entries) {
    rows.push(
      <MessageScrollerItem
        key={entry.id}
        messageId={entry.kind === "user" ? entry.id : undefined}
        scrollAnchor={entry.kind === "user"}
      >
        {date?.separator && (
          <Marker variant="separator" className="mb-4 text-xs">
            <MarkerContent>{date.separator}</MarkerContent>
          </Marker>
        )}
        <EntryView
          date={date}
          session={session}
          turn={turn}
          entry={entry}
          open={isExpanded(manual, turn, entry)}
          onOpenChange={(open) => onToggle(entry.id, open)}
        />
      </MessageScrollerItem>,
    );
    if (summary && summary.afterId === entry.id) rows.push(summaryRow);
  }
  rows.push(galleryRow, webPreviewsRow, changesRow);
  return <>{rows}</>;
}

function AssignmentLabel({ id }: { id: string }) {
  const navigation = useChildNavigation();
  const assignment = navigation?.rows.find((row) => row.id === id);
  return assignment?.description || assignment?.title || m.sessions_chat_turn();
}

function TurnSummaryRow({
  count,
  durationMs,
  open,
  onOpenChange,
}: {
  count: number;
  durationMs: number | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const parts = [
    durationMs !== null
      ? m.sessions_chat_turn_worked({ duration: formatDuration(durationMs) })
      : m.sessions_chat_turn(),
    m.sessions_chat_turn_items({ count }),
  ];
  return (
    <button
      type="button"
      aria-expanded={open}
      onClick={() => onOpenChange(!open)}
      className="flex w-full items-center gap-2 rounded-md py-1 text-left text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:ring-3 focus-visible:ring-ring/50"
    >
      <ChevronRight
        className={cn("size-3.5 transition-transform", open && "rotate-90")}
      />
      <span>{parts.join(" · ")}</span>
      <span className="h-px flex-1 bg-border" />
    </button>
  );
}

function EntryView({
  session,
  turn,
  entry,
  date,
  open,
  onOpenChange,
}: {
  session: AgentSessionKeyDto;
  turn: TimelineTurn;
  entry: TimelineEntry;
  date: MessageDate | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  switch (entry.kind) {
    case "delegation":
      return (
        <ChildGroup
          rows={entry.assignments}
          open={open}
          onOpenChange={onOpenChange}
        />
      );
    case "directed":
      return <DirectedMessage session={session} item={entry.item} />;
    case "user":
    case "message":
      return (
        <ChatMessage
          date={date}
          session={session}
          item={entry.item}
          interrupted={
            entry.kind === "message" && answerInterrupted(turn, entry.id)
          }
          streaming={
            entry.kind === "message" &&
            turn.live &&
            turn.entries.at(-1)?.id === entry.id
          }
        />
      );
    case "reasoning":
      return (
        <TraceStep
          open={open}
          onOpenChange={onOpenChange}
          icon={<Brain />}
          title={
            turn.live && turn.entries.at(-1)?.id === entry.id
              ? m.sessions_chat_reasoning_live()
              : m.sessions_chat_reasoning()
          }
        >
          <div className="text-sm whitespace-pre-wrap text-muted-foreground">
            <ReasoningText session={session} item={entry.item} />
          </div>
        </TraceStep>
      );
    case "tools":
      return (
        <ToolGroup
          session={session}
          rows={entry.rows}
          open={open}
          onOpenChange={onOpenChange}
        />
      );
    case "plan":
      return <PlanBlock item={entry.item} />;
    case "question":
      return <QuestionRecord item={entry.item} />;
    case "notice":
      return (
        <Notice
          item={entry.item}
          count={entry.count}
          open={open}
          onOpenChange={onOpenChange}
        />
      );
    case "outcome":
      return <OutcomeMarker item={entry.item} />;
  }
}

function ReasoningText({
  session,
  item,
}: {
  session: AgentSessionKeyDto;
  item: Extract<AgentActivityItemDto, { kind: "reasoning" }>;
}) {
  const detail = useItemDetail(session, item, item.hasDetail);
  return (
    <>{item.hasDetail ? (detailText(detail) ?? item.summary) : item.summary}</>
  );
}

function TraceStep({
  open,
  onOpenChange,
  icon,
  title,
  meta,
  preview,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  icon: ReactNode;
  title: ReactNode;
  meta?: ReactNode;
  /** Shown under the title whether or not the detail is open. */
  preview?: ReactNode;
  children: ReactNode;
}) {
  return (
    <Trace>
      <TraceCollapsible open={open} onOpenChange={onOpenChange}>
        <TraceCollapsibleTrigger className="w-full py-1">
          <TraceLine className="flex-1">
            <TraceIcon>{icon}</TraceIcon>
            <TraceTitle>{title}</TraceTitle>
            {meta}
          </TraceLine>
        </TraceCollapsibleTrigger>
        {preview && <div className="ps-6 py-1">{preview}</div>}
        <TraceCollapsibleContent>{children}</TraceCollapsibleContent>
      </TraceCollapsible>
    </Trace>
  );
}

const TOOL_ICONS: Record<string, ReactNode> = {
  read: <FileText />,
  edit: <Pencil />,
  delete: <Trash2 />,
  move: <MoveRight />,
  search: <Search />,
  execute: <SquareTerminal />,
  think: <Brain />,
  fetch: <Globe />,
  switch_mode: <ListChecks />,
  other: <Wrench />,
};

function ToolGroup({
  session,
  rows,
  open,
  onOpenChange,
}: {
  session: AgentSessionKeyDto;
  rows: ToolRow[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  if (rows.length === 1) {
    return <ToolRowView session={session} row={rows[0]} />;
  }
  const last = rows[rows.length - 1].item;
  return (
    <TraceStep
      open={open}
      onOpenChange={onOpenChange}
      icon={<Wrench />}
      title={m.sessions_chat_tools({ count: rows.length })}
      meta={
        <TraceDescription className="min-w-0 flex-1 truncate text-xs">
          {last.summary}
        </TraceDescription>
      }
    >
      <div className="flex flex-col">
        {rows.map((row) => (
          <ToolRowView key={row.item.id} session={session} row={row} />
        ))}
      </div>
    </TraceStep>
  );
}

function ToolRowView({
  session,
  row,
}: {
  session: AgentSessionKeyDto;
  row: ToolRow;
}) {
  const [open, setOpen] = useState(false);
  const { item, permission } = row;
  return (
    <TraceStep
      open={open}
      onOpenChange={setOpen}
      icon={TOOL_ICONS[item.tool] ?? TOOL_ICONS.other}
      title={item.summary || m.sessions_chat_tool_untitled()}
      meta={
        <>
          {permission && <PermissionOutcome record={permission} />}
          <ToolStatus status={item.status} />
        </>
      }
      preview={
        item.media.length > 0 && (
          <ChatMediaView
            session={session}
            media={item.media.map((segment) => chatMediaOf(item.id, segment))}
          />
        )
      }
    >
      {open && (
        <>
          <ToolChildren ids={item.sessions} />
          <ItemDetail session={session} item={item} />
        </>
      )}
    </TraceStep>
  );
}

function ToolStatus({ status }: { status: AgentActivityItemDto["status"] }) {
  switch (status) {
    case "in_progress":
      return (
        <Loader2
          className="size-3.5 shrink-0 animate-spin"
          aria-label={m.sessions_chat_tool_running()}
        />
      );
    case "failed":
      return (
        <AlertCircle
          className="size-3.5 shrink-0 text-destructive"
          aria-label={m.sessions_chat_tool_failed()}
        />
      );
    case "completed":
      return (
        <CircleCheck
          className="size-3.5 shrink-0"
          aria-label={m.sessions_chat_tool_completed()}
        />
      );
    default:
      return (
        <CircleDashed
          className="size-3.5 shrink-0"
          aria-label={m.sessions_chat_tool_pending()}
        />
      );
  }
}

function interactionOutcome(record: InteractionRecord): string {
  switch (record.state) {
    case "answered":
      if (record.declined) return m.sessions_chat_request_declined();
      return record.option
        ? m.sessions_chat_request_answered_option({ option: record.option })
        : m.sessions_chat_request_answered();
    case "cancelled":
      return m.sessions_chat_request_cancelled();
    case "expired":
      return m.sessions_chat_request_expired();
    case "pending":
      return "";
  }
}

function PermissionOutcome({ record }: { record: InteractionRecord }) {
  return (
    <span className="max-w-1/2 shrink-0 rounded-sm bg-muted px-1.5 text-xs wrap-anywhere text-muted-foreground">
      {interactionOutcome(record)}
    </span>
  );
}

function QuestionRecord({ item }: { item: InteractionRecord }) {
  return (
    <Marker>
      <MarkerIcon>
        <ListChecks />
      </MarkerIcon>
      <MarkerContent>
        {item.summary} — {interactionOutcome(item)}
      </MarkerContent>
    </Marker>
  );
}

function PlanBlock({
  item,
}: {
  item: Extract<AgentActivityItemDto, { kind: "plan" }>;
}) {
  return (
    <section
      aria-label={m.sessions_chat_plan()}
      className="flex flex-col gap-1.5 rounded-lg border px-3 py-2"
    >
      <h3 className="text-xs font-medium text-muted-foreground">
        {m.sessions_chat_plan()}
      </h3>
      <ol className="flex flex-col gap-1">
        {item.entries.map((entry, index) => (
          <li key={index} className="flex items-start gap-2 text-sm">
            {entry.status === "completed" ? (
              <CircleCheck className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
            ) : entry.status === "in_progress" ? (
              <Loader2 className="mt-0.5 size-4 shrink-0 animate-spin text-muted-foreground" />
            ) : (
              <CircleDashed className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
            )}
            <span
              className={cn(
                "min-w-0 break-words",
                entry.status === "completed" &&
                  "text-muted-foreground line-through",
              )}
            >
              {entry.content}
            </span>
          </li>
        ))}
      </ol>
    </section>
  );
}

function noticeTitle(item: NoticeItem): string {
  switch (item.kind) {
    case "error":
      return m.sessions_chat_notice_error();
    case "warning":
      return m.sessions_chat_notice_warning();
    case "generic":
      return m.sessions_chat_notice_generic({ label: item.label });
    case "mode_change":
      return m.sessions_chat_notice_mode({ mode: item.summary });
    case "config_change":
      return m.sessions_chat_notice_config();
    case "interaction":
      return `${item.summary} — ${interactionOutcome(item)}`;
  }
}

function Notice({
  item,
  count,
  open,
  onOpenChange,
}: {
  item: NoticeItem;
  count: number;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const title = noticeTitle(item);
  const repeats =
    count > 1 ? (
      <span className="shrink-0 text-xs">
        {m.sessions_chat_repeats({ count })}
      </span>
    ) : null;
  if ((item.kind === "error" || item.kind === "warning") && item.summary) {
    const error = item.kind === "error";
    return (
      <TraceStep
        open={open}
        onOpenChange={onOpenChange}
        icon={
          error ? (
            <AlertCircle className="text-destructive" />
          ) : (
            <TriangleAlert />
          )
        }
        title={
          error ? <span className="text-destructive">{title}</span> : title
        }
        meta={repeats}
      >
        <pre className="max-h-60 overflow-auto rounded-md bg-muted/60 px-3 py-2 font-mono text-xs whitespace-pre-wrap break-words">
          {item.summary}
        </pre>
      </TraceStep>
    );
  }
  return (
    <Marker>
      <MarkerIcon>
        {item.kind === "error" ? (
          <AlertCircle />
        ) : item.kind === "warning" ? (
          <TriangleAlert />
        ) : (
          <Wrench />
        )}
      </MarkerIcon>
      <MarkerContent>{title}</MarkerContent>
      {repeats}
    </Marker>
  );
}

function OutcomeMarker({ item }: { item: OutcomeItem }) {
  let text: string;
  let failed = false;
  if (item.kind === "interrupted") {
    text = m.sessions_chat_outcome_interrupted();
    failed = true;
  } else if (item.kind === "status_failure") {
    text = m.sessions_chat_outcome_error();
    failed = true;
  } else {
    switch (item.reason) {
      case "cancelled":
        text = m.sessions_chat_outcome_cancelled();
        break;
      case "max_tokens":
        text = m.sessions_status_reason_max_tokens();
        break;
      case "max_turn_requests":
        text = m.sessions_status_reason_max_turn_requests();
        break;
      case "refusal":
        text = m.sessions_status_reason_refusal();
        break;
      default:
        text = m.sessions_chat_outcome_error();
        failed = true;
    }
  }
  return (
    <Marker variant="separator" className={cn(failed && "text-destructive")}>
      <MarkerIcon>{failed ? <AlertCircle /> : <CircleSlash />}</MarkerIcon>
      <MarkerContent>{text}</MarkerContent>
    </Marker>
  );
}
