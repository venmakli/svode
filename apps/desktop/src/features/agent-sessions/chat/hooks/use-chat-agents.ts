import { useCallback, useEffect, useState } from "react";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import { useSessionRuntime } from "../../hooks/use-session-runtime";
import { listChatAgents } from "../api/chat";
import type { ChatAgents } from "../model/agents";

/**
 * The agents a new session draft offers, read when the draft opens, each
 * time `enabled` turns on and on demand; reading starts no agent process.
 */
export function useChatAgents(enabled = true) {
  const { connected } = useSessionRuntime();
  const copy = getActiveCopySession();
  const [state, setState] = useState<{ copy: number | undefined; agents: ChatAgents | null; failed: boolean }>({ copy, agents: null, failed: false });
  const agents = state.copy === copy ? state.agents : null;
  const failed = state.copy === copy && state.failed;
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    if (!enabled || !connected) return;
    let current = true;
    listChatAgents().then(
      (next) => {
        if (!current) return;
        if (getActiveCopySession() !== copy) return;
        setState({ copy, agents: next, failed: false });
      },
      (error: unknown) => {
        console.error("Failed to read the chat agents:", error);
        if (current && getActiveCopySession() === copy) setState((previous) => ({
          copy, agents: previous.copy === copy ? previous.agents : null, failed: true,
        }));
      },
    );
    return () => {
      current = false;
    };
  }, [attempt, enabled, connected, copy]);
  const reload = useCallback(() => setAttempt((value) => value + 1), []);
  return { agents, failed, reload };
}
