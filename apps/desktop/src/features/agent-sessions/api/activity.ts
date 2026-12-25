import {
  subscribeAgentSession,
  unsubscribeAgentSession,
  type AgentActivityMessageDto,
  type AgentSessionKeyDto,
  type AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { applyAgentActivityMessage, withoutTransientActivity } from "../model/activity";
import * as m from "@/paraglide/messages.js";

export {
  agentRuntimeErrorCode,
  answerAgentInteraction,
  cancelAgentChild,
  cancelAgentTurn,
  promptAgentSession,
  readAgentActivityDetail,
} from "@/platform/agent-runtime/agent-runtime-api";
export type {
  AgentActivityItemDto,
  AgentAssignmentDto,
  AgentAnswerOutcomeDto,
  AgentDetailOutcomeDto,
  AgentInteractionAnswerDto,
  AgentPendingInteractionDto,
  AgentRuntimeErrorCode,
  AgentSessionKeyDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";

export interface AgentActivityTransport {
  subscribe: (
    session: AgentSessionKeyDto,
    onMessage: (message: AgentActivityMessageDto) => void,
    assignment?: string | null,
  ) => Promise<number>;
  unsubscribe: (subscription: number, lease?: string) => Promise<void>;
}

const runtimeTransport: AgentActivityTransport = {
  subscribe: subscribeAgentSession,
  unsubscribe: unsubscribeAgentSession,
};

export interface AgentActivitySubscription {
  close: () => void;
}

/**
 * Follows a session's activity: every state starts from a runtime snapshot,
 * so a reload or a lost delivery never replays messages. A seq gap drops the
 * local state and subscribes again.
 */
export function openAgentSessionActivity(
  session: AgentSessionKeyDto,
  onState: (state: AgentSessionSnapshotDto) => void,
  onError: (error: unknown) => void,
  transport: AgentActivityTransport = runtimeTransport,
  assignment?: string | null,
): AgentActivitySubscription {
  let closed = false;
  let generation = 0;
  let delivery: Promise<number> | null = null;

  const release = (subscription: Promise<number>) => {
    subscription.then((id) => transport.unsubscribe(id, session.lease)).catch(() => undefined);
  };

  const start = () => {
    const own = ++generation;
    let current: AgentSessionSnapshotDto | null = null;
    const invalidate = () => {
      if (!current) return;
      const retained = withoutTransientActivity(current);
      const changed = retained !== current;
      current = null;
      if (changed) onState(retained);
    };
    const subscription = transport.subscribe(session, (message) => {
      if (closed || own !== generation) return;
      if (message.type === "unavailable") {
        invalidate();
        onError(new Error(m.runtime_error_connection_unavailable()));
        return;
      }
      if (message.type === "snapshot" && (
        message.value.session.agent !== session.agent ||
        message.value.session.namespace !== session.namespace ||
        message.value.session.sessionId !== session.sessionId
      )) {
        return;
      }
      const step = applyAgentActivityMessage(current, message);
      if (step.kind === "state") {
        current = step.state;
        onState(step.state);
      } else if (step.kind === "resubscribe") {
        invalidate();
        release(subscription);
        start();
      }
    }, assignment);
    delivery = subscription;
    subscription.catch((error: unknown) => {
      if (!closed && own === generation) {
        invalidate();
        onError(error);
      }
    });
  };

  start();
  return {
    close: () => {
      if (closed) return;
      closed = true;
      if (delivery) release(delivery);
    },
  };
}
