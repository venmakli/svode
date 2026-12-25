import {
  agentQueue,
  type QueueMessage,
  type QueueAction,
  type QueueReply,
} from "@/platform/agent-runtime/agent-queue";
import {
  wireSessionKey,
  type AgentSessionKeyDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import {
  sendChatAttachments,
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
} from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import type { LinkedSessionSourceView } from "../../api";

export function openQueue(session: AgentSessionKeyDto, projectPath: string) {
  const queue = agentQueue(session, projectPath);
  return {
    ...queue,
    upload: (
      operation: string,
      expectedTurn: string | null,
      action: QueueAction,
      parts: unknown[],
      mark: QueueMessage["mark"],
      copySession: number | undefined,
      execution: LinkedSessionSourceView | undefined,
      signal: AbortSignal,
      onProgress: (update: {
        phase: "uploading" | "sending";
        sentBytes: number;
        totalBytes: number;
      }) => void,
    ) => {
      if (execution && (!execution.lease || !execution.participantId))
        throw new Error(m.runtime_error_connection_unavailable());
      const intent =
        action.kind === "save"
          ? { kind: action.kind, row: action.row, version: action.version }
          : action.kind === "send"
            ? { kind: action.kind, mode: action.mode }
            : { kind: "enqueue" };
      return sendChatAttachments<
        | QueueReply
        | { status: "unknown" }
        | { status: "not_sent"; reason: string },
        Parameters<typeof onProgress>[0]
      >(
        {
          projectPath,
          attempt: operation,
          lease: execution?.lease,
          expectedParticipant: execution?.participantId,
          intent: {
            target: { kind: "existing", session: wireSessionKey(session) },
            parts,
            settings: [],
            mark,
            queue: { ...intent, expectedTurn },
          },
        },
        copySession,
        onProgress,
        signal,
      );
    },
  };
}

// The stream invalidates the server snapshot. Only the read also reports
// steering support for the current agent connection.
export function followQueue(queue: ReturnType<typeof openQueue>) {
  type Data = Awaited<ReturnType<typeof queue.snapshot>>;
  let current: Data | null = null;
  let request = 0;
  let subscription: number | null = null;
  let generation = 0;
  let supported = false;
  let opening = false;
  let retry: ReturnType<typeof setTimeout> | undefined;
  const listeners = new Set<() => void>();

  function publish(value: Data | null) {
    current = value;
    for (const listener of listeners) listener();
  }
  function disconnect() {
    generation++;
    request++;
    opening = false;
    clearTimeout(retry);
    if (subscription !== null)
      void queue.close(subscription).catch(() => undefined);
    subscription = null;
  }
  function recover() {
    disconnect();
    publish(null);
    if (listeners.size) retry = setTimeout(() => void refresh(), 1500);
  }
  function watch() {
    if (opening || subscription !== null) return;
    opening = true;
    const epoch = generation;
    void queue
      .watch((message) => {
        if (generation !== epoch) return;
        if (message.type === "unavailable") recover();
        else void refresh();
      })
      .then(
        (id) => {
          if (generation !== epoch) {
            void queue.close(id).catch(() => undefined);
            return;
          }
          opening = false;
          subscription = id;
          void refresh();
        },
        () => {
          if (generation === epoch) recover();
        },
      );
  }
  async function refresh() {
    if (!listeners.size) return null;
    const id = ++request;
    try {
      const value = await queue.snapshot();
      if (id === request) {
        clearTimeout(retry);
        supported = true;
        publish(value);
        watch();
      }
      return value;
    } catch (error) {
      if (id === request) {
        const cause = error instanceof Error ? error.cause : error;
        const code =
          cause && typeof cause === "object" && "class" in cause
            ? cause.class
            : null;
        if (
          !(
            error instanceof RuntimeCapabilityUnavailableError ||
            error instanceof RuntimeCopySupersededError
          ) &&
          code !== "remote_capability_unavailable" &&
          (supported ||
            code === "runtime_unavailable" ||
            code === "runtime_restarted" ||
            code === "remote_connection_unavailable")
        )
          recover();
        else {
          disconnect();
          publish(null);
        }
      }
      return null;
    }
  }
  return {
    ...queue,
    refresh,
    async reconnect() {
      disconnect();
      return refresh();
    },
    accept(value: Data) {
      if (!listeners.size) return;
      if (!current || value.revision >= current.revision)
        publish({ ...value, steerTurn: current?.steerTurn });
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      if (listeners.size === 1) void refresh();
      return () => {
        listeners.delete(listener);
        if (!listeners.size) {
          disconnect();
          current = null;
        }
      };
    },
    read: () => current,
  };
}
