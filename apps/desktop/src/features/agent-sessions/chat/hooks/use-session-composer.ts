import { useSessionExecution } from "../../hooks/session-execution-context";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import { useSpace } from "@/features/space";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useState,
  useSyncExternalStore,
} from "react";
import {
  agentRuntimeErrorCode,
  answerAgentInteraction,
  cancelAgentTurn,
  type AgentInteractionAnswerDto,
  type AgentSessionKeyDto,
  type AgentSessionSnapshotDto,
  type AgentSettingValueDto,
} from "../api/chat";
import type { SessionActivity } from "../api/session-activity";
import type { DraftPart } from "../model/attachments";
import { draftValues, sessionDraftKey } from "../model/composer";
import { attachPlan, withDraftValue } from "../model/session-controls";
import {
  cancelSendConfirmation,
  checkSessionAttachmentOutcome,
  errorMessage,
  registerSessionSendTarget,
  resumeSessionSend,
  sendSessionDraft,
  sessionSendState,
  subscribeSessionSend,
  type SendRefusal,
} from "./session-send";
import { useSessionQueue } from "./use-session-queue";
import { useComposerDraft } from "./use-composer-draft";
import type { AttachOutcome } from "./use-session-opening";

const NO_VALUES: AgentSettingValueDto[] = [];

export function useSessionComposer(
  sessionId: string,
  session: AgentSessionKeyDto,
  snapshot: AgentSessionSnapshotDto | null,
  activity: SessionActivity | null,
  attach?: (
    settings: AgentSettingValueDto[],
    confirmed: boolean,
  ) => Promise<AttachOutcome>,
  sessionValues: AgentSettingValueDto[] = NO_VALUES,
  available = true,
) {
  const draftKey = sessionDraftKey(sessionId);
  const [draft, updateDraft] = useComposerDraft(draftKey);
  const subscribe = useCallback(
    (listener: () => void) => subscribeSessionSend(draftKey, listener),
    [draftKey],
  );
  const sendState = useSyncExternalStore(subscribe, () =>
    sessionSendState(draftKey),
  );
  const execution = useSessionExecution();
  const artifactProjectPath = useSpace((state) => state.activeRootPath);
  const projectPath = session.projectPath ?? artifactProjectPath;
  const copySession = getActiveCopySession();
  const target = useMemo(
    () => ({
      draftKey,
      sessionId,
      session,
      activity,
      attach,
      sessionValues,
      projectPath,
      copySession,
      artifactProjectPath,
      execution,
    }),
    [
      activity,
      attach,
      draftKey,
      session,
      sessionId,
      sessionValues,
      projectPath,
      copySession,
      artifactProjectPath,
      execution,
    ],
  );
  useLayoutEffect(() => registerSessionSendTarget(target), [target]);

  // Reloaded drafts follow the runtime to settle the old prompt. An attempt
  // already owned by this document keeps following it when a chat remounts.
  useEffect(() => {
    if (snapshot && draft.sending) resumeSessionSend(target);
  }, [draft.sending, snapshot, target]);

  const agent = session.agent;
  const chosen = draftValues(draft, agent);
  const plan = attachPlan(sessionValues, chosen);
  const attached = snapshot?.writer === "acp";
  const planned = chosen.length > 0;
  useEffect(() => {
    if (attached && planned) updateDraft({ settings: null });
  }, [attached, planned, updateDraft]);
  const choose = useCallback(
    (value: AgentSettingValueDto) =>
      updateDraft((latest) => ({
        ...latest,
        settings: {
          agent,
          values: withDraftValue(draftValues(latest, agent), value),
        },
      })),
    [agent, updateDraft],
  );
  const [stopRefusal, setStopRefusal] = useState<SendRefusal | null>(null);
  const [answerError, setAnswerError] = useState<string | null>(null);
  const running = snapshot ? snapshot.turn.phase !== "none" : false;
  const cancelling = snapshot?.turn.phase === "cancelling";

  const sending = sendState.busy || Boolean(draft.sending);
  const queue = useSessionQueue(target, snapshot, available, sending);
  const stopQueue = queue.stop;
  const stop = useCallback(() => {
    if (!available || !running || cancelling) return;
    if (stopQueue) return stopQueue();
    void cancelAgentTurn(session).catch((error: unknown) => {
      setStopRefusal({
        code: agentRuntimeErrorCode(error),
        message: errorMessage(error),
      });
    });
  }, [available, cancelling, running, session, stopQueue]);

  const answer = useCallback(
    async (interaction: string, value: AgentInteractionAnswerDto) => {
      if (!available) return;
      setAnswerError(null);
      try {
        // `not_pending` means the request was closed meanwhile; the
        // session's state shows its outcome.
        await answerAgentInteraction(session, interaction, value);
      } catch (error) {
        setAnswerError(errorMessage(error));
      }
    },
    [available, session],
  );

  return {
    draftKey,
    draft,
    setParts: (parts: DraftPart[]) => updateDraft({ parts, notSent: false }),
    plan,
    choose,
    sending,
    queue,
    checkAttachmentOutcome: draft.sending?.attachment
      ? () => checkSessionAttachmentOutcome(target)
      : undefined,
    running,
    cancelling,
    refusal: sendState.refusal ?? stopRefusal,
    answerError,
    send: () => {
      setStopRefusal(null);
      if (available) return sendSessionDraft(target);
      return Promise.resolve();
    },
    sendDictated: () => {
      if (available) void sendSessionDraft(target, { dictated: true });
    },
    confirmation: sendState.confirmation && !attached,
    confirmSend: () =>
      available
        ? sendSessionDraft(target, { confirmed: true })
        : Promise.resolve(),
    cancelConfirmation: () => cancelSendConfirmation(draftKey),
    stop,
    answer,
  };
}
