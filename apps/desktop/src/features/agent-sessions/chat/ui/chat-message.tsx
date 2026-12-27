import { GitBranch, LoaderCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import { useMessageFork } from "../hooks/use-session-fork";
import { Bubble, BubbleContent } from "@/components/ui/bubble";
import { CodeBlockCopyButton } from "@/components/ui/code-block";
import {
  Message,
  MessageContent,
  MessageFooter,
} from "@/components/ui/message";
import * as m from "@/paraglide/messages.js";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { AgentActivityItemDto, AgentSessionKeyDto } from "../api/chat";
import { useVersionedItemDetail } from "../hooks/use-item-detail";
import {
  requiresSessionSource,
  sessionFileAttachment,
  useSessionFileOrigin,
} from "../hooks/use-session-file";
import { hasUserMessageText, messageParts } from "../model/attachments";
import type { MessageDate } from "../model/message-dates";
import { AgentMessageContent } from "./agent-text";
import { AttachmentBadge, ImageMark } from "./attachment-badge";
import { detailNotice, detailText } from "./item-detail";

export function ChatMessage({
  session,
  item,
  date,
  interrupted,
  streaming,
}: {
  session: AgentSessionKeyDto;
  item: Extract<
    AgentActivityItemDto,
    { kind: "user_message" | "agent_message" }
  >;
  interrupted: boolean;
  streaming: boolean;
  date: MessageDate | null;
}) {
  const { detail, current } = useVersionedItemDetail(
    session,
    item,
    item.hasDetail,
  );
  const expanded = item.hasDetail ? detailText(detail) : null;
  const text = expanded ?? item.summary;
  // Display may fall back to a summary or an earlier read. Neither is a
  // source for actions on the complete message or on any of its code blocks.
  const intact =
    !interrupted &&
    item.status !== "failed" &&
    (!item.hasDetail ||
      (detail?.outcome === "available" && detail.blocks[0]?.type === "text"));
  const continuous = intact && (!item.hasDetail || current);
  const complete = continuous && !streaming;
  const user = item.kind === "user_message";
  const fork = useMessageFork(item, text, complete);
  const canCopy =
    complete &&
    (user ? hasUserMessageText(item.segments, text) : text.trim().length > 0);
  const notice =
    !user && item.hasDetail && detail && expanded === null
      ? (detailNotice(detail) ?? m.sessions_chat_detail_not_provided())
      : null;

  return (
    <Message align={user ? "end" : "start"}>
      <MessageContent>
        {user ? (
          <Bubble variant="secondary" align="end">
            <BubbleContent className="whitespace-pre-wrap">
              <UserMessageText session={session} item={item} text={text} />
            </BubbleContent>
          </Bubble>
        ) : (
          <AgentMessageContent
            session={session}
            itemId={item.id}
            text={text}
            media={item.media}
            streaming={streaming}
            sourceState={
              !intact
                ? "incomplete"
                : !continuous
                  ? "refreshing"
                  : streaming
                    ? "growing"
                    : "complete"
            }
          />
        )}
        {notice !== null && (
          <p
            className="text-xs text-muted-foreground"
            data-agent-message-incomplete
          >
            {m.sessions_chat_message_incomplete({ reason: notice })}
          </p>
        )}
        {(canCopy || date || fork) && (
          <MessageFooter
            className="flex-wrap gap-x-1"
            key={JSON.stringify([
              session.projectPath,
              session.lease,
              session.agent,
              session.namespace,
              session.sessionId,
              item.id,
            ])}
          >
            {date && (
              <time dateTime={date.iso} title={date.full} aria-label={date.full}>
                {date.label}
              </time>
            )}
            {canCopy && (
              <CodeBlockCopyButton
                key={text}
                data-slot="message-copy-button"
                type="button"
                value={text}
                copyLabel={m.sessions_chat_copy_message()}
                copiedLabel={m.sessions_chat_copied()}
                failedLabel={m.sessions_chat_copy_failed()}
              />
            )}
            {fork && <ForkAction action={fork} />}
          </MessageFooter>
        )}
      </MessageContent>
    </Message>
  );
}

/**
 * The user's message with its attachments as badges: its segments, and
 * links the agent replayed as text; anything unrecognized stays text.
 */
function UserMessageText({
  session,
  item,
  text,
}: {
  session: AgentSessionKeyDto;
  text: string;
  item: Extract<AgentActivityItemDto, { kind: "user_message" }>;
}) {
  const origin = useSessionFileOrigin(session);
  const observe = origin
    ? (
        attachment: import("../model/attachments").Attachment,
        reference: import("@/platform/content-source/content-source-api").SessionSourceReference,
      ) =>
        requiresSessionSource(origin, attachment.path) ||
        attachment.source === "retained"
          ? sessionFileAttachment(origin, attachment, reference)
          : attachment
    : undefined;
  return messageParts(
    item.segments,
    text,
    origin?.remote ?? isRemoteCopyKey(session.sessionId),
    observe,
    item.id,
  ).map((part, index) => {
    switch (part.type) {
      case "text":
        return <span key={index}>{part.text}</span>;
      case "attachment":
        return (
          <AttachmentBadge
            key={index}
            attachment={part.attachment}
            variant="outline"
            className="bg-background"
          />
        );
      case "image":
        return <ImageMark key={index} name={part.name} />;
    }
  });
}

function ForkAction({ action }: { action: NonNullable<ReturnType<typeof useMessageFork>> }) {
  const outcome = action.selected?.outcome;
  const pending = outcome === "pending";
  const label = pending ? m.sessions_chat_fork_pending() : m.sessions_chat_fork();
  return (
    <>
      {(pending || (action.show && outcome !== "load_failed")) && (
        <Button
          type="button"
          variant="ghost"
          size="icon-xs"
          title={label}
          aria-label={label}
          aria-busy={pending}
          disabled={action.busy}
          onClick={action.run}
        >
          {pending ? <LoaderCircle className="animate-spin" /> : <GitBranch />}
        </Button>
      )}
      {outcome && !pending && (
        <span role="status" className="min-w-0 basis-full text-xs whitespace-normal text-muted-foreground">
          {outcome === "refused" && m.sessions_chat_fork_refused()}
          {outcome === "history_mismatch" && m.sessions_chat_fork_mismatch()}
          {outcome === "load_failed" && (
            <>
              {m.sessions_chat_fork_load_failed()}
              <Button type="button" size="xs" variant="link" onClick={action.run}>
                {m.sessions_chat_fork_retry()}
              </Button>
            </>
          )}
          {outcome === "unknown" && (
            <>
              {m.sessions_chat_fork_unknown()}
              <Button type="button" size="xs" variant="link" onClick={action.refresh}>
                {m.sessions_chat_fork_refresh()}
              </Button>
            </>
          )}
        </span>
      )}
    </>
  );
}
