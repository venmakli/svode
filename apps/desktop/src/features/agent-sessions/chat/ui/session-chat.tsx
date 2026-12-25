import { useMemo, useEffect, useState, type ReactNode } from "react";
import { Copy, RotateCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import type {
  AgentExternalLivenessDto,
  AgentSessionKeyDto,
  AgentSessionValuesDto,
  AgentSettingValueDto,
} from "../api/chat";
import {
  endComposerHandover,
  useRequestedComposerFocus,
  type ComposerFocusRequest,
} from "../hooks/use-composer-focus";
import { useAgentSessionCatalog } from "../../hooks/use-agent-session-catalog";
import { useSessionRuntime } from "../../hooks/use-session-runtime";
import { sessionRuntimeMessage } from "../../model/runtime-status";
import { withoutTransientActivity } from "../../model/activity";
import { useSessionActivity } from "../hooks/use-session-activity";
import { useSessionSettings } from "../hooks/use-session-settings";
import { useSessionComposer } from "../hooks/use-session-composer";
import { canSendToSession, type SendRefusal } from "../hooks/session-send";
import type {
  AttachOutcome,
  ContinueRefusal,
} from "../hooks/use-session-opening";
import { takeEscape } from "@/shared/lib/escape-key";
import type { ScopeMark } from "../../lib";
import { isKeyTaken } from "../../lib/session-content";
import type { ChatSessionState } from "../model/interface";
import { plannedSettings, sessionControls } from "../model/session-controls";
import { toolCallOf } from "../model/timeline";
import { AgentModelButton } from "./agent-button";
import { unavailableText } from "./agent-recovery";
import { ChatDropSurface } from "./chat-drop-surface";
import { SessionForkContext, useSessionFork } from "../hooks/use-session-fork";
import { HistoryHeader } from "./history-header";
import { ChildPeeks } from "./child-peeks";
import { ChildBadges } from "./child-badges";
import { DelegationContext, useDelegation } from "../hooks/use-delegation";
import { ChatTimeline } from "./chat-timeline";
import { QueueList } from "./queue-list";
import { Composer } from "./composer";
import { PendingCard } from "./pending-card";
import { ScopeLabel } from "./scope-mark";
import {
  ContextIndicator,
  ModeSelect,
  SettingRefusalLine,
} from "./session-controls";
import * as m from "@/paraglide/messages.js";

const BOTTOM_ATTRIBUTE = "data-session-chat-bottom";

/** Continuing a session the chat only read: its first send attaches it. */
export interface ChatContinuation {
  liveness: AgentExternalLivenessDto;
  attaching: boolean;
  refusal: ContinueRefusal | null;
  /** What the session's own last turn gives attaching it (DF-171 R2). */
  sessionValues: AgentSessionValuesDto | null;
  /**
   * Attaches the session for its first send with the values chosen before
   * it; `confirmed` while a turn is open.
   */
  attach: (
    settings: AgentSettingValueDto[],
    confirmed: boolean,
  ) => Promise<AttachOutcome>;
  /** Reads the history again while another process writes to the session. */
  refresh: () => void;
  refreshing: boolean;
  /** Manual fallback while another process writes to the session. */
  onCopyResumeCommand: (() => void) | null;
}

/**
 * The chat of a session the Svode runtime drives: its timeline and, at the
 * bottom of the surface, the composer or the agent's current request in
 * its place. Leaving the surface never stops the agent.
 */
export function SessionChat({
  sessionId,
  session,
  scope,
  epoch = 0,
  continuation,
  focusRequest = null,
  onOpenInTerminal,
  onStateChange,
}: {
  /** Catalogue id; the composer draft belongs to it. */
  sessionId: string;
  session: AgentSessionKeyDto;
  /** The Space the session works in; it does not change. */
  scope: ScopeMark | null;
  /** A new value follows the session anew, as after it was attached again. */
  epoch?: number;
  /** Present for a session opened in the chat rather than created there. */
  continuation?: ChatContinuation;
  /** The opener asks for focus in the composer, as a row of the sidebar. */
  focusRequest?: ComposerFocusRequest | null;
  /** The full history in the agent's terminal; between turns only. */
  onOpenInTerminal?: (() => void) | null;
  /** Receives the session and its turn while the chat shows it, then null. */
  onStateChange?: (state: ChatSessionState | null) => void;
}) {
  const {
    snapshot: delivered,
    error,
    activity,
  } = useSessionActivity(session, epoch);
  const runtime = useSessionRuntime();
  const available = runtime.available && !error;
  const snapshot = useMemo(
    () =>
      !available && delivered?.assignments?.length
        ? withoutTransientActivity(delivered)
        : delivered,
    [delivered, available],
  );
  // A replay carries no turn outcomes: the catalogue status tells whether
  // the last turn failed (DF-226 R3).
  const status = useAgentSessionCatalog(
    (state) =>
      state.sessions.find((known) => known.id === sessionId)?.status ?? null,
  );
  const composer = useSessionComposer(
    sessionId,
    session,
    snapshot,
    activity,
    continuation?.attach,
    continuation?.sessionValues?.values,
    available,
  );
  const settings = useSessionSettings(session);
  const fork = useSessionFork(
    session,
    snapshot,
    available &&
      !composer.sending &&
      !continuation?.attaching &&
      !continuation?.refreshing,
    epoch,
  );
  // When the request card replaces the field, or the field comes back,
  // focus follows only if it was in what is being replaced. This is read
  // while the replaced part is still mounted.
  const delegation = useDelegation(
    snapshot?.assignments ?? [],
    available && snapshot?.connection === "ready" && snapshot.writer === "acp",
  );
  const pendingId = snapshot?.pending?.id ?? null;
  const [focusMove, setFocusMove] = useState({ pendingId, inside: false });
  if (focusMove.pendingId !== pendingId) {
    setFocusMove({
      pendingId,
      inside: Boolean(document.activeElement?.closest(`[${BOTTOM_ATTRIBUTE}]`)),
    });
  }
  const moveFocus = focusMove.inside;

  const shown = snapshot !== null;
  // A read session is continued by attaching it first (`04`, opening and
  // continuing): at unknown liveness after an inline confirmation, never
  // while another process writes to it.
  const read = shown && snapshot.writer !== "acp" && continuation !== undefined;
  const externalWriter = read && continuation.liveness === "external_active";
  // Only the opener's request moves focus into the field as the chat
  // opens; focus held for a send that replaced the surface comes back by
  // the composer's own focus return.
  const requestedFocus = useRequestedComposerFocus(
    focusRequest,
    shown,
    shown && !snapshot.pending && !externalWriter,
  );
  // Text typed after the first send of a new session draft waits for this
  // chat's bottom only until it shows (DF-199).
  const { draftKey } = composer;
  useEffect(() => {
    if (shown) endComposerHandover(draftKey);
  }, [draftKey, shown]);
  const turnActive = composer.running || pendingId !== null;
  const { agent, namespace, sessionId: keyId, lease, projectPath } = session;
  useEffect(() => {
    if (!shown) return;
    onStateChange?.({
      session: {
        agent,
        namespace,
        sessionId: keyId,
        ...(lease ? { lease, projectPath } : {}),
      },
      turnActive,
    });
  }, [
    agent,
    keyId,
    namespace,
    lease,
    projectPath,
    onStateChange,
    shown,
    turnActive,
  ]);
  useEffect(() => () => onStateChange?.(null), [onStateChange]);

  if (!snapshot) {
    return error ? (
      <ChatDropSurface refusal={m.sessions_chat_unavailable()}>
        <ChatUnavailable
          retry={runtime.available ? () => activity?.refresh() : undefined}
        />
      </ChatDropSurface>
    ) : (
      <ChatDropSurface refusal={m.sessions_chat_history_loading()}>
        <div className="flex h-full flex-col gap-3 px-6 py-4" aria-busy="true">
          <Skeleton className="h-6 w-2/3 self-end" />
          <Skeleton className="h-16 w-full" />
        </div>
      </ChatDropSurface>
    );
  }

  const pending = snapshot.pending;
  const canSend =
    available &&
    !composer.queue.busy &&
    !composer.queue.data?.sendingOperation &&
    canSendToSession(
      snapshot,
      read && !externalWriter && !continuation.attaching,
    );
  // A send attaches a read session itself; Desktop asks for a confirmation
  // only while a turn is open (DF-231).
  const send = () => void composer.send();
  const between = !composer.running && !pending;
  // Before the chat attaches a session it read, the values are chosen into
  // the draft and the first send attaches the session with them (DF-171
  // R3); then they change on the session the runtime drives, also during a
  // turn: the agent applies them to the next one.
  const planning = read && !externalWriter;
  const shownSettings = planning
    ? plannedSettings(snapshot.settings, composer.plan)
    : snapshot.settings;
  const canChange =
    available &&
    (planning
      ? !composer.sending && !continuation.attaching
      : snapshot.writer === "acp" && snapshot.connection !== "closed");
  const changing = planning ? null : settings.changing;
  const mode = sessionControls(shownSettings).mode;
  const changeSetting = (value: AgentSettingValueDto) => {
    if (planning) composer.choose(value);
    else void settings.change(value);
  };
  const planRefusal =
    continuation?.refusal?.outcome === "setting_refused"
      ? continuation.refusal.refusal
      : null;
  // A drop goes into the draft only while the field is there to take it.
  const dropRefusal = pending
    ? m.sessions_chat_drop_answer_first()
    : externalWriter
      ? m.sessions_chat_external_writer()
      : composer.sending || continuation?.attaching
        ? m.sessions_chat_sending()
        : null;

  return (
    <DelegationContext.Provider value={delegation}>
      <ChatDropSurface
        refusal={dropRefusal}
        className="flex h-full min-h-0 flex-col"
        onKeyDown={(event) => {
          // Esc stops a running turn anywhere in the session, after menus
          // and comboboxes had their chance to close.
          if (event.key !== "Escape" || isKeyTaken(event.nativeEvent)) return;
          if (!composer.running || pending?.child) return;
          takeEscape(event.nativeEvent);
          composer.stop();
        }}
      >
        <SessionForkContext.Provider value={fork}>
          <ChatTimeline
            session={session}
            workOwner={sessionId}
            snapshot={snapshot}
            status={status}
            header={
              <HistoryHeader
                snapshot={snapshot}
                onOpenInTerminal={onOpenInTerminal}
                canOpenInTerminal={between}
              />
            }
          />
        </SessionForkContext.Provider>
        {/* The timeline's column plus its padding and scrollbar room, so the
          composer lines up with the messages. */}
        <div
          {...{ [BOTTOM_ATTRIBUTE]: "" }}
          ref={(node) => delegation.setBottom(node)}
          tabIndex={-1}
          className="mx-auto flex max-h-[90%] w-full max-w-[calc(var(--container-3xl)+--spacing(16))] shrink-0 flex-col gap-1.5 px-8 pt-2"
        >
          {composer.refusal && <RefusalLine refusal={composer.refusal} />}
          {settings.refusal && (
            <SettingRefusalLine
              refusal={settings.refusal}
              settings={snapshot.settings}
            />
          )}
          {continuation?.refusal &&
            continuation.refusal.outcome !== "setting_refused" && (
              <ContinueRefusalLine refusal={continuation.refusal} />
            )}
          {!available && (
            <p className="text-xs text-muted-foreground">
              {sessionRuntimeMessage(runtime)}
              {Boolean(error) && runtime.available && (
                <Button
                  className="ms-2"
                  size="xs"
                  variant="outline"
                  onClick={() => activity?.refresh(true)}
                >
                  {m.sessions_chat_agent_retry()}
                </Button>
              )}
            </p>
          )}
          {available && composer.confirmation && read && !pending && (
            <AttachConfirmation
              onConfirm={() => void composer.confirmSend()}
              onCancel={composer.cancelConfirmation}
            />
          )}
          {composer.draft.notSent && !planRefusal && (
            <p className="pb-1 text-xs text-destructive">
              {m.sessions_chat_not_sent()}
            </p>
          )}
          {composer.queue.error && (
            <p role="alert" className="text-xs text-destructive">
              {composer.queue.error}
            </p>
          )}
          <ChildBadges />
          <QueueList queue={composer.queue} commands={snapshot.commands} />
          {pending ? (
            <fieldset
              disabled={!available}
              className="m-0 min-w-0 border-0 p-0"
            >
              <PendingCard
                key={pending.id}
                session={session}
                pending={pending}
                toolCall={
                  pending.child
                    ? null
                    : toolCallOf(snapshot, pending.toolCallId)
                }
                takeFocus={moveFocus}
                cancelling={!pending.child && composer.cancelling}
                error={composer.answerError}
                onAnswer={(answer) => void composer.answer(pending.id, answer)}
                onStop={composer.stop}
              />
            </fieldset>
          ) : externalWriter ? (
            <ExternalWriter continuation={continuation} available={available} />
          ) : (
            <div>
              {planRefusal && (
                <div className="pb-1">
                  <SettingRefusalLine
                    refusal={planRefusal}
                    settings={snapshot.settings}
                  />
                </div>
              )}
              <Composer
                draftKey={composer.draftKey}
                parts={composer.draft.parts}
                onPartsChange={composer.setParts}
                onSend={send}
                onCheckAttachmentSend={composer.checkAttachmentOutcome}
                onDictatedSend={composer.sendDictated}
                onStop={composer.stop}
                during={composer.queue.during}
                running={composer.running}
                cancelling={composer.cancelling}
                canStop={available}
                sending={composer.sending || Boolean(continuation?.attaching)}
                canSend={canSend}
                placeholder={m.sessions_chat_placeholder_continue()}
                promptSuggestion={
                  snapshot.writer === "acp" && snapshot.connection === "ready"
                    ? snapshot.promptSuggestion
                    : null
                }
                autoFocus={requestedFocus || moveFocus}
                commands={snapshot.commands}
                controls={
                  <AgentModelButton
                    agent={session.agent}
                    draft={null}
                    settings={shownSettings}
                    unavailableModel={
                      planning
                        ? (continuation.sessionValues?.unavailableModel ?? null)
                        : null
                    }
                    canChange={canChange}
                    changing={changing}
                    onChange={changeSetting}
                  />
                }
              />
            </div>
          )}
          <ComposerFooter>
            {scope && <ScopeLabel mark={scope} />}
            <div className="ms-auto flex min-w-0 items-center gap-1">
              {mode && (
                <ModeSelect
                  mode={mode}
                  canChange={canChange}
                  changing={changing === mode.id}
                  onChange={changeSetting}
                />
              )}
              <ContextIndicator usage={snapshot.usage} />
            </div>
          </ComposerFooter>
        </div>
      </ChatDropSurface>
      <ChildPeeks session={session} />
    </DelegationContext.Provider>
  );
}

export function ComposerFooter({ children }: { children: ReactNode }) {
  return (
    <div className="flex min-h-6 items-center gap-2 px-1 text-xs text-muted-foreground">
      {children}
    </div>
  );
}

function RefusalLine({ refusal }: { refusal: SendRefusal }) {
  let text: string;
  switch (refusal.code) {
    case "turn_active":
      text = m.sessions_chat_refusal_turn_active();
      break;
    case "auth_required":
      text = m.sessions_chat_refusal_auth();
      break;
    case "file_unavailable":
      text = m.sessions_chat_refusal_file_unavailable();
      break;
    case "connection_closed":
    case "connection_not_found":
    case "session_not_found":
    case "writer_required":
      text = m.sessions_chat_refusal_connection();
      break;
    default:
      text = m.sessions_chat_refusal_other({ message: refusal.message });
  }
  return <p className="text-xs break-words text-destructive">{text}</p>;
}

/**
 * Inline confirmation of the first send after reading while a turn is
 * open that another process may run (C7, one attempt; DF-231 R2).
 */
function AttachConfirmation({
  onConfirm,
  onCancel,
}: {
  onConfirm: () => void;
  onCancel: () => void;
}) {
  return (
    <div
      role="group"
      aria-label={m.sessions_chat_attach_title()}
      className="flex flex-col gap-2 rounded-lg border p-3 text-sm"
    >
      <p>{m.sessions_chat_attach_turn_open_description()}</p>
      <div className="flex flex-wrap justify-end gap-2">
        <Button size="sm" variant="ghost" onClick={onCancel}>
          {m.project_cancel()}
        </Button>
        <Button size="sm" onClick={onConfirm}>
          {m.sessions_chat_attach_confirm()}
        </Button>
      </div>
    </div>
  );
}

/**
 * In place of the composer while another process writes to the session:
 * the timeline is a snapshot of what was read, which "Refresh" reads again
 * (`04`, opening an existing session).
 */
function ExternalWriter({
  continuation: { refresh, refreshing, onCopyResumeCommand },
  available,
}: {
  continuation: ChatContinuation;
  available: boolean;
}) {
  return (
    <div className="flex flex-wrap items-center gap-2 rounded-lg border p-3 text-sm">
      <div className="min-w-0 flex-1">
        <p>{m.sessions_chat_external_writer()}</p>
        <p className="text-xs text-muted-foreground">
          {m.sessions_chat_snapshot()}
        </p>
      </div>
      <Button
        size="sm"
        variant="outline"
        disabled={refreshing || !available}
        onClick={refresh}
      >
        <RotateCw data-icon="inline-start" />
        {refreshing
          ? m.sessions_chat_snapshot_refreshing()
          : m.sessions_chat_snapshot_refresh()}
      </Button>
      <Button
        size="sm"
        variant="outline"
        disabled={!onCopyResumeCommand}
        onClick={() => onCopyResumeCommand?.()}
      >
        <Copy data-icon="inline-start" />
        {m.sessions_action_copy_resume_command()}
      </Button>
    </div>
  );
}

function ContinueRefusalLine({
  refusal,
}: {
  refusal: Exclude<ContinueRefusal, { outcome: "setting_refused" }>;
}) {
  const text =
    refusal.outcome === "unavailable"
      ? unavailableText(refusal.reason)
      : refusal.outcome === "auth_required"
        ? m.sessions_chat_refusal_auth()
        : m.sessions_chat_refusal_other({ message: refusal.message });
  return <p className="text-xs break-words text-destructive">{text}</p>;
}

function ChatUnavailable({ retry }: { retry?: () => void }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-2 px-6 text-sm text-muted-foreground">
      {m.sessions_chat_unavailable()}
      {retry && (
        <Button size="sm" variant="outline" onClick={retry}>
          {m.sessions_chat_agent_retry()}
        </Button>
      )}
    </div>
  );
}
