import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import {
  getActiveCopySession,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import { useNewSessionTarget } from "../../hooks/use-new-session-target";
import { useSessionExecution } from "../../hooks/session-execution-context";
import { useSessionRuntime } from "../../hooks/use-session-runtime";
import { signalSessionMessage } from "@/features/navigation";
import { getSpaceSnapshot, useSpace } from "@/features/space";
import {
  agentRuntimeErrorCode,
  agentSettingRefusal,
  startAgentSession,
  type AgentLaunchUnavailableDto,
  type AgentSessionKeyDto,
} from "../api/chat";
import { defaultAgentValues, draftAgent } from "../model/agents";
import type { SettingValue } from "../model/session-controls";
import {
  isDraftBlank,
  normalizeDraftParts,
  promptParts,
  type DraftPart,
} from "../model/attachments";
import {
  beginDraftSend,
  endDraftSend,
  draftSendActive,
  newSessionDraftKey,
  passDraftSend,
  sessionDraftKey,
  updateComposerDraft,
  type ComposerDraft,
} from "../model/composer";
import { recheckAttachments } from "./use-attachment-preview";
import { useChatAgents } from "./use-chat-agents";
import { useChosenAgentSettings } from "./use-chosen-agent-settings";
import { useComposerDraft } from "./use-composer-draft";
import { passComposerFocus } from "./use-composer-focus";
import { useDefaultAgent } from "./use-default-agent";
import type { UpdateKeptValues } from "./use-draft-settings";
import { errorMessage, type SendRefusal } from "./session-send";
import {
  attachmentRefusal,
  attachmentSendParts,
  checkAttachmentSend,
  holdUnknownAttachmentSend,
  runAttachmentSend,
} from "./chat-attachment-send";

export interface StartedSession {
  sessionId: string;
  session: AgentSessionKeyDto;
}

export type DraftRefusal =
  | ({ kind: "runtime" } & SendRefusal)
  | { kind: "unavailable"; reason: AgentLaunchUnavailableDto };

/**
 * A new session draft (Stage 10 `04`, new session): the chosen agent and
 * Space, the setting values and the text, kept for the window. It starts
 * with the device's default agent and its values, the mode included, and
 * a change in the draft stays in the draft (Stage 11 `03`). The draft
 * shows no session; where the agent has evidence for it, the draft's
 * session exists without a prompt, so its settings and commands show and
 * change before the first send. A draft session that takes values only
 * with the first send, or the agent's last declarations without a draft
 * session, show the settings while the draft keeps the chosen values. The
 * first send creates the session, or sends the prompt to the draft's one,
 * which then enters the catalogue.
 */
export function useNewSessionDraft(
  initialSpacePath: string,
  onStarted: (started: StartedSession) => void,
) {
  const draftKey = newSessionDraftKey(initialSpacePath);
  const [draft, updateDraft] = useComposerDraft(draftKey);
  const runtime = useSessionRuntime();
  const copySession = getActiveCopySession();
  const artifactPath = useSpace((state) => state.activeRootPath);
  const execution = useSessionExecution();
  const lease = execution?.lease;
  const projectPath = execution
    ? (execution.projectPath ?? null)
    : artifactPath;
  const opening = useRef<object | null>(null);
  useLayoutEffect(() => {
    opening.current = {};
    return () => {
      opening.current = null;
    };
  }, [draftKey, projectPath, copySession, lease, artifactPath]);
  const spacePath = draft.spacePath ?? initialSpacePath;
  const target = useNewSessionTarget({ spaceId: null, spacePath });
  // A remote draft must belong to an issued, ready scope of the active
  // project. It cannot start on another machine while its list loads.
  const scopeStatus = execution
    ? execution.available
      ? spacePath === execution.projectPath
        ? "ready"
        : (execution.spaces?.find((space) => space.path === spacePath)
            ?.status ?? "missing")
      : "missing"
    : runtime.remote || isRemoteCopyKey(spacePath)
      ? target.status
      : "ready";
  const available =
    runtime.available &&
    runtime.deviceAgentsSupported &&
    scopeStatus === "ready";
  const { agents, failed: agentsFailed, reload } = useChatAgents(available);
  const defaultAgent = useDefaultAgent(available);
  // No agent starts before the draft knows which one it begins with.
  const agent =
    available && agents && defaultAgent.loaded
      ? draftAgent(agents, draft.agent, defaultAgent.value?.agent ?? null)
      : null;
  // Until the draft keeps values of its own it has the default agent's.
  const valuesOf = useCallback(
    (latest: ComposerDraft): SettingValue[] =>
      latest.settings?.agent === agent
        ? latest.settings.values
        : defaultAgentValues(
            latest.settings ? null : defaultAgent.value,
            agent,
          ),
    [agent, defaultAgent.value],
  );
  const values = valuesOf(draft);
  const updateValues = useCallback<UpdateKeptValues>(
    (change) => {
      if (!agent) return;
      updateDraft((latest) => ({
        ...latest,
        settings: { agent, values: change(valuesOf(latest)) },
      }));
    },
    [agent, updateDraft, valuesOf],
  );
  const chosen = useChosenAgentSettings({
    agent,
    cwd: spacePath,
    offer:
      agents?.agents.find((candidate) => candidate.agent === agent)?.offer ??
      null,
    values,
    updateValues,
  });
  const { readiness, hold, snapshot } = chosen;
  const [refusal, setRefusal] = useState<DraftRefusal | null>(null);
  const ready =
    readiness.state === "checked" && readiness.check.state === "ready";

  // Nothing tells whether a send cut by a reload reached the agent: the
  // text comes back marked, and the user decides.
  const interrupted = Boolean(draft.sending);
  const [sending, setSending] = useState(false);
  useEffect(() => {
    if (
      interrupted &&
      !draft.sending?.attachment &&
      !sending &&
      !draftSendActive(draftKey)
    ) {
      updateDraft({ sending: null, notSent: true });
    }
  }, [draftKey, draft.sending?.attachment, interrupted, sending, updateDraft]);

  const send = useCallback(async () => {
    if (
      isDraftBlank(draft.parts) ||
      !agent ||
      sending ||
      draft.sending?.attachment ||
      chosen.changing
    ) {
      return;
    }
    if (
      !ready ||
      !available ||
      draftSendActive(draftKey) ||
      getActiveCopySession() !== copySession
    )
      return;
    let attachmentParts;
    try {
      attachmentParts = attachmentSendParts(draft.parts,projectPath,Boolean(execution));
    } catch (error) {
      setRefusal({ kind: "runtime", code: null, message: errorMessage(error) });
      return;
    }
    const issued = opening.current;
    const current = () =>
      opening.current === issued &&
      issued !== null &&
      getActiveCopySession() === copySession &&
      getSpaceSnapshot().activeRootPath === artifactPath;
    setRefusal(null);
    chosen.dismissRefusal();
    beginDraftSend(draftKey);
    setSending(true);
    updateDraft({ sending: { previousTurnId: null }, notSent: false });
    try {
      const attachment =
        attachmentParts && projectPath
          ? await runAttachmentSend(
              draftKey,
              projectPath,
              copySession,
              { kind: "new", agent, cwd: spacePath },
              attachmentParts,
              values,
              hold,
              draft.mark,
              null,
              execution,
            )
          : null;
      if (attachment?.status === "not_sent") {
        updateDraft((latest) =>
          endDraftSend(draftKey, {
            ...latest,
            parts: normalizeDraftParts([
              ...latest.parts,
              ...(latest.sending?.attachment?.afterParts ?? []),
            ]),
            ...(latest.sending?.attachment?.afterMark
              ? { mark: latest.sending.attachment.afterMark }
              : {}),
            sending: null,
            notSent: true,
          }),
        );
        if (current())
          setRefusal({
            kind: "runtime",
            code: null,
            message: attachmentRefusal(attachment.reason),
          });
        recheckAttachments();
        return;
      }
      if (attachment && attachment.status !== "accepted") {
        holdUnknownAttachmentSend(draftKey);
        return;
      }
      const started = attachment
        ? { outcome: "started" as const, ...attachment }
        : await startAgentSession(
            {
              agent,
              cwd: spacePath,
              settings: values,
              prompt: promptParts(draft.parts),
              hold,
              // A request a Svode action put in carries its mark (Stage 11 1.E).
              mark: draft.mark,
            },
            lease,
            projectPath ?? undefined,
          );
      if (started.outcome === "started") {
        let later: DraftPart[] = [];
        let laterMark: ComposerDraft["mark"] = undefined;
        updateDraft((latest) => {
          later = latest.sending?.attachment?.afterParts ?? [];
          laterMark = latest.sending?.attachment?.afterMark;
          return { parts: [] };
        });
        // The first send keeps the new session in Now (`01`, decision 16).
        if (current()) signalSessionMessage(started.sessionId);
        // What was typed during the send and the focus go to the composer
        // of the created session (DF-199).
        const sessionKey = sessionDraftKey(started.sessionId);
        if (later.length)
          updateComposerDraft(sessionKey, (next) => ({
            ...next,
            parts: normalizeDraftParts([...next.parts, ...later]),
          }));
        passDraftSend(draftKey, sessionKey);
        if (laterMark) updateComposerDraft(sessionKey, { mark: laterMark });
        passComposerFocus(draftKey, sessionKey);
        if (current())
          onStarted({
            sessionId: started.sessionId,
            session: {
              ...started.session,
              ...(lease
                ? { lease, projectPath: projectPath ?? undefined }
                : {}),
            },
          });
        return;
      }
      updateDraft((latest) =>
        endDraftSend(draftKey, { ...latest, sending: null }),
      );
      setRefusal({ kind: "unavailable", reason: started.reason });
      reload();
    } catch (error) {
      const code = agentRuntimeErrorCode(error);
      updateDraft((latest) =>
        endDraftSend(draftKey, {
          ...latest,
          sending: null,
          notSent: code ? latest.notSent : true,
        }),
      );
      // A value the new session does not offer keeps the draft with its
      // reason; nothing was sent.
      const setting = agentSettingRefusal(error);
      if (setting) {
        chosen.refuse(setting);
      } else {
        setRefusal({ kind: "runtime", code, message: errorMessage(error) });
        if (code === "file_unavailable") recheckAttachments();
      }
    } finally {
      setSending(false);
    }
  }, [
    agent,
    chosen,
    draft,
    draftKey,
    hold,
    onStarted,
    ready,
    reload,
    available,
    copySession,
    projectPath,
    lease,
    artifactPath,
    execution,
    sending,
    spacePath,
    updateDraft,
    values,
  ]);

  const checkAttachmentOutcome = async () => {
    const issued = opening.current;
    const result = await checkAttachmentSend(draftKey, execution);
    if (!result) return;
    const { outcome, pending } = result;
    if (outcome.status === "unknown" || outcome.status === "pending") return;
    const current =
      issued !== null &&
      opening.current === issued &&
      getActiveCopySession() === copySession &&
      getSpaceSnapshot().activeRootPath === artifactPath &&
      projectPath === pending.projectPath;
    // Read the authoritative draft entry again after Check; dictation and
    // typing meanwhile belong to the subsequent draft, not the old prompt.
    if (outcome.status === "accepted") {
      let later: DraftPart[] = [];
      let laterMark: ComposerDraft["mark"] = undefined;
      let applied = false;
      updateDraft((latest) => {
        if (latest.sending?.attachment?.attempt !== pending.attempt)
          return latest;
        applied = true;
        later = latest.sending.attachment.afterParts ?? [];
        laterMark = latest.sending.attachment.afterMark;
        return { parts: [] };
      });
      if (!applied) return;
      if (later.length || laterMark)
        updateComposerDraft(sessionDraftKey(outcome.sessionId), (next) => ({
          ...next,
          parts: normalizeDraftParts([...next.parts, ...later]),
          ...(laterMark ? { mark: laterMark } : {}),
        }));
      if (current) {
        signalSessionMessage(outcome.sessionId);
        onStarted({
          sessionId: outcome.sessionId,
          session: {
            ...outcome.session,
            ...(lease ? { lease, projectPath: projectPath ?? undefined } : {}),
          },
        });
      }
    } else if (outcome.status === "not_sent") {
      let applied = false;
      updateDraft((latest) => {
        if (latest.sending?.attachment?.attempt !== pending.attempt)
          return latest;
        applied = true;
        return {
          ...latest,
          parts: normalizeDraftParts([
            ...latest.parts,
            ...(latest.sending.attachment.afterParts ?? []),
          ]),
          ...(latest.sending.attachment.afterMark
            ? { mark: latest.sending.attachment.afterMark }
            : {}),
          sending: null,
          notSent: true,
        };
      });
      if (!applied) return;
      if (current)
        setRefusal({
          kind: "runtime",
          code: null,
          message: attachmentRefusal(outcome.reason),
        });
      recheckAttachments();
    }
  };

  return {
    draftKey,
    draft,
    runtime,
    scopeStatus,
    available,
    agentsLoading:
      runtime.remote &&
      available &&
      !agentsFailed &&
      (!agents || !defaultAgent.loaded),
    setParts: (parts: DraftPart[]) => updateDraft({ parts, notSent: false }),
    agents,
    agentsFailed,
    reloadAgents: reload,
    agent,
    chooseAgent: (next: string) => {
      setRefusal(null);
      chosen.dismissRefusal();
      updateDraft({ agent: next });
    },
    readiness,
    retryAgent: chosen.retry,
    /** After sign-in: read the agents' sign-in again and start the agent anew. */
    recheckAgent: () => {
      reload();
      chosen.retry();
    },
    spacePath,
    execution,
    chooseMachine: (
      source: import("../../api").LinkedSessionSourceView | undefined,
    ) => {
      if (sending || draft.sending) return;
      if (source && (!source.available || !source.projectPath)) return;
      setRefusal(null);
      chosen.dismissRefusal();
      updateDraft({
        execution: source
          ? {
              ...source.address,
              machineName: source.machineName,
              groupId: source.groupId,
              originAdmission: source.originAdmission,
              targetAdmission: source.targetAdmission,
              participantId: source.participantId,
            }
          : undefined,
        spacePath: source?.projectPath ?? initialSpacePath,
        agent: null,
        settings: null,
      });
    },
    chooseSpace: (path: string) => updateDraft({ spacePath: path }),
    /** The draft session's settings, commands and usage once it exists. */
    snapshot,
    /** The settings the draft shows, with the values it keeps. */
    settings: chosen.settings,
    /** The draft keeps the chosen values until the first send. */
    keepsValues: chosen.keepsValues,
    /** The settings come from the agent's last session on this device. */
    recordedSettings: chosen.recorded,
    /** Settings whose options show after a session with the chosen model. */
    settingsWithoutVariants: chosen.withoutVariants,
    /** Nothing declared yet: the agent's settings show after the first send. */
    settingsAfterSend: chosen.settingsAfterSend,
    changeSetting: chosen.changeSetting,
    changingSetting: chosen.changing,
    settingRefusal: chosen.refusal,
    sending: sending || Boolean(draft.sending?.attachment),
    checkAttachmentOutcome: draft.sending?.attachment
      ? checkAttachmentOutcome
      : undefined,
    refusal,
    send,
  };
}
