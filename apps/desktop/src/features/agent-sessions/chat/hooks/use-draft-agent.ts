import { useCallback, useEffect, useMemo, useState } from "react";
import * as m from "@/paraglide/messages.js";
import { getActiveCopySession, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {useSessionExecution} from "../../hooks/session-execution-context";
import {useSessionRuntime} from "../../hooks/use-session-runtime";
import {
  holdDraftAgent,
  releaseDraftAgent,
  type AgentCheckDto,
  type AgentSessionKeyDto,
} from "../api/chat";

export type DraftAgentState =
  | { state: "idle" }
  | { state: "connecting" }
  | { state: "checked"; check: AgentCheckDto }
  /** The draft could not ask the app at all. */
  | { state: "failed"; message: string };

interface DraftHold {
  hold: number | null;
  /** The session the draft created without a prompt, if the agent allows it. */
  session: AgentSessionKeyDto | null;
  /** The draft session takes the draft's values only with the first send. */
  keepsValuesUntilSend: boolean;
}

const NO_HOLD: DraftHold = {
  hold: null,
  session: null,
  keepsValuesUntilSend: false,
};

/**
 * Choosing an agent in a draft is a lifecycle boundary: its connection
 * starts and stays while the draft keeps the agent and Space, so the draft
 * shows the agent's readiness before the first prompt. Where the agent's
 * recorded evidence allows it, the draft also gets its session, whose
 * settings and commands show before the first send (Stage 11 `03`): the one
 * draft-session seam of a new session draft, an Actor binding and the
 * device's default agent.
 */
export function useDraftAgent(agent: string | null, cwd: string) {
  const [attempt, setAttempt] = useState(0);
  const [result, setResult] = useState<{
    key: string;
    value: DraftAgentState;
    hold: DraftHold;
  } | null>(null);
  const { available, epoch,sourceEpoch } = useSessionRuntime();
  const execution=useSessionExecution(); const lease=execution?.lease;const projectPath=execution?.projectPath;
  const enabled = execution ? available : !isRemoteCopyKey(cwd) || available;
  const copySession = getActiveCopySession();
  const key = JSON.stringify([agent, cwd, attempt, enabled, copySession, epoch,lease,sourceEpoch]);
  useEffect(() => {
    if (!agent || !enabled) return;
    let current = true;
    let hold: number | null = null;
    const sameCopy = () => getActiveCopySession() === copySession;
    const release = () => {
      if (hold !== null && (lease || sameCopy())) void releaseDraftAgent(hold,lease).catch(() => {});
    };
    holdDraftAgent(agent, cwd,lease,projectPath)
      .then((outcome) => {
        hold = outcome.hold;
        if (!current || !sameCopy()) {
          release();
          return;
        }
        setResult({
          key,
          value: { state: "checked", check: outcome.check },
          hold: {
            hold: outcome.hold,
            session: outcome.session,
            keepsValuesUntilSend: outcome.keepsValuesUntilSend,
          },
        });
      })
      .catch((error: unknown) => {
        if (!current || !sameCopy()) return;
        const message = error instanceof Error ? error.message : error;
        setResult({
          key,
          value: {
            state: "failed",
            message:
              typeof message === "string" && message.trim() && !message.includes("[object Object]")
                ? message
                : m.sessions_chat_agent_prepare_failed(),
          },
          hold: NO_HOLD,
        });
      });
    return () => {
      current = false;
      release();
    };
  }, [agent, cwd, key, enabled, copySession,lease,projectPath]);
  const retry = useCallback(() => setAttempt((value) => value + 1), []);
  // Reconnecting to the same Space needs a new hold even if the agent
  // and Space keys repeat. Never re-expose the previous hold meanwhile.
  if (result && result.key !== key) setResult(null);
  const current = result && result.key === key ? result : null;
  const value = current?.value ?? null;
  const readiness = useMemo<DraftAgentState>(
    () => (!agent ? { state: "idle" } : (value ?? { state: "connecting" })),
    [agent, value],
  );
  const { hold, session, keepsValuesUntilSend } = current?.hold ?? NO_HOLD;
  return { readiness, retry, hold, session, keepsValuesUntilSend };
}
