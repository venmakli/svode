import { useCallback, useEffect, useState } from "react";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import {useSessionExecution} from "../../hooks/session-execution-context";
import {useSessionRuntime} from "../../hooks/use-session-runtime";
import { listChatAgents } from "../api/chat";
import type { ChatAgents } from "../model/agents";

/**
 * The agents a new session draft offers, read when the draft opens, each
 * time `enabled` turns on and on demand; reading starts no agent process.
 */
export function useChatAgents(enabled = true) {
  const { connected, deviceAgentsSupported, epoch, remote,sourceEpoch } =
    useSessionRuntime();
  const lease=useSessionExecution()?.lease;
  const copy = lease?`${lease}:${sourceEpoch??""}`:getActiveCopySession();
  const active = enabled && connected && deviceAgentsSupported;
  const sourceActive = remote ? active : connected;
  const [state, setState] = useState<{
    copy: number | string | undefined;
    sourceActive: boolean;
    epoch: number;
    agents: ChatAgents | null;
    failed: boolean;
  }>({ copy, sourceActive, epoch, agents: null, failed: false });
  if (
    state.copy !== copy ||
    state.sourceActive !== sourceActive ||
    state.epoch !== epoch
  ) {
    setState({ copy, sourceActive, epoch, agents: null, failed: false });
  }
  const agents =
    state.copy === copy &&
    sourceActive &&
    state.sourceActive &&
    state.epoch === epoch
      ? state.agents
      : null;
  const failed =
    state.copy === copy &&
    sourceActive &&
    state.sourceActive &&
    state.epoch === epoch &&
    state.failed;
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    if (!active) return;
    let current = true;
    listChatAgents(lease).then(
      (next) => {
        if (!current || (lease?`${lease}:${sourceEpoch??""}`:getActiveCopySession()) !== copy) return;
        setState({ copy, sourceActive, epoch, agents: next, failed: false });
      },
      (error: unknown) => {
        if (!current || (lease?`${lease}:${sourceEpoch??""}`:getActiveCopySession()) !== copy) return;
        console.error("Failed to read the chat agents:", error);
        setState((previous) => ({
          copy,
          sourceActive,
          epoch,
          agents: previous.copy === copy ? previous.agents : null,
          failed: true,
        }));
      },
    );
    return () => {
      current = false;
    };
  }, [attempt, active, copy, epoch, sourceActive,lease,sourceEpoch]);
  const reload = useCallback(() => {
    setState((previous) => ({ ...previous, failed: false }));
    setAttempt((value) => value + 1);
  }, []);
  return { agents, failed, reload };
}
