import {
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import * as m from "@/paraglide/messages.js";
import type {
  QueueAction,
  QueueRow,
  QueueMessage,
} from "@/platform/agent-runtime/agent-queue";
import { RuntimeOutcomeUnknownError } from "@/platform/runtime/client";
import { openQueue, followQueue } from "../api/queue";
import type { AgentSessionSnapshotDto } from "../api/chat";
import { promptParts, type DraftPart } from "../model/attachments";
import { queueReason, editedMessage, type DuringTurn } from "../model/queue";
import {
  attachmentRefusal,
  attachmentSendParts,
  withQueueUpload,
} from "./chat-attachment-send";
import {
  errorMessage,
  sendDuringTurn,
  type SessionSendTarget,
} from "./session-send";

const empty = () => null;
const idle = () => () => undefined;

// Only the window that acquired this exact version may reopen its editor.
// No message contents or delivery state are kept here.
const edits = new Map<string, number>();

export function useSessionQueue(
  target: SessionSendTarget,
  snapshot: AgentSessionSnapshotDto | null,
  available: boolean,
  sending: boolean,
) {
  const {
    projectPath,
    session: { agent, namespace, sessionId, lease },
    execution,
    copySession,
  } = target;
  const { phase, turnId } = snapshot?.turn ?? {};
  const active = phase === "none" ? null : (turnId ?? null);
  const pending = !!snapshot?.pending;
  const writer = snapshot?.writer;
  const connection = snapshot?.connection;
  const scope = useMemo(
    () =>
      available && projectPath && writer
        ? { agent, namespace, sessionId, lease, projectPath, copySession }
        : null,
    [
      agent,
      namespace,
      sessionId,
      projectPath,
      lease,
      available,
      writer,
      copySession,
    ],
  );
  const queue = useMemo(
    () => (scope ? followQueue(openQueue(scope, scope.projectPath)) : null),
    [scope],
  );
  const data = useSyncExternalStore(
    queue?.subscribe ?? idle,
    queue?.read ?? empty,
  );
  const context = useMemo(
    () => ({ active, phase, pending, connection, queue }),
    [active, phase, pending, connection, queue],
  );
  const [verified, setVerified] = useState(context);
  useEffect(() => {
    if (!queue || verified === context) return;
    let cancelled = false;
    void queue.refresh().then(() => {
      if (!cancelled) setVerified(context);
    });
    return () => {
      cancelled = true;
    };
  }, [queue, context, verified]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const lock = useRef(false);
  const stopping = useRef(false);
  const ready =
    verified === context &&
    !!data &&
    writer === "acp" &&
    connection === "ready" &&
    !pending &&
    (phase === "none" || (phase === "running" && !!active));
  const enabled = ready && !busy && !sending && !data?.sendingOperation;
  const steer = !!active && data?.steerTurn === active;
  const primary: "steer" | "enqueue" = steer ? "steer" : "enqueue";
  const mode: "steer" | "replace" | "prompt" = active
    ? steer
      ? "steer"
      : "replace"
    : "prompt";

  async function change(
    action: QueueAction,
    parts?: DraftPart[],
    message?: QueueMessage,
  ) {
    if (!queue) return;
    const operation = crypto.randomUUID();
    try {
      const uploadParts =
        action.kind === "save"
          ? parts?.filter(
              (p) =>
                p.type !== "attachment" || p.attachment.source !== "retained",
            )
          : parts;
      const transfer = uploadParts
        ? attachmentSendParts(uploadParts, projectPath, !!execution)
        : null;
      if (transfer && message?.attempt)
        throw new Error(m.sessions_queue_files());
      const reply = transfer
        ? await withQueueUpload(target.draftKey, (signal, onProgress) =>
            queue.upload(
              operation,
              active,
              action,
              transfer,
              message?.mark,
              copySession,
              execution,
              signal,
              onProgress,
            ),
          )
        : await queue.change(operation, active, action);
      if ("status" in reply)
        throw new Error(
          reply.status === "not_sent"
            ? attachmentRefusal(reply.reason)
            : m.sessions_queue_unconfirmed(),
        );
      if (!reply.applied)
        throw new Error(queueReason(reply.reason ?? { kind: "stale" }));
      if (action.kind === "edit") edits.set(action.row, action.version + 1);
      if (
        action.kind === "cancel_edit" ||
        action.kind === "save" ||
        action.kind === "remove"
      )
        edits.delete(action.row);
      queue.accept(reply.snapshot);
    } catch (reason) {
      if (reason instanceof RuntimeOutcomeUnknownError) {
        const fresh = await queue.reconnect();
        if (
          action.kind === "enqueue" &&
          fresh?.rows.some((row) => row.id === operation)
        )
          return;
        throw new Error(m.sessions_queue_unconfirmed(), { cause: reason });
      }
      throw reason;
    } finally {
      void queue.refresh();
    }
  }
  async function perform(
    action: QueueAction,
    parts?: DraftPart[],
    message?: QueueMessage,
  ) {
    const stop = action.kind === "stop";
    const gate = stop ? stopping : lock;
    if (gate.current || (!enabled && !stop)) return;
    gate.current = true;
    if (!stop) setBusy(true);
    setError(null);
    try {
      await change(action, parts, message);
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      gate.current = false;
      if (!stop) setBusy(false);
    }
  }
  function send(mode: DuringTurn) {
    if (!enabled || lock.current || !active) return;
    setError(null);
    void sendDuringTurn(target, (draft) => {
      const message = { parts: promptParts(draft.parts), mark: draft.mark };
      return change(
        mode === "enqueue"
          ? { kind: "enqueue", message }
          : { kind: "send", mode, source: { kind: "draft", message } },
        draft.parts,
        message,
      );
    });
  }
  function save(row: QueueRow, parts: DraftPart[]) {
    try {
      const message = editedMessage(parts, row.message);
      void perform(
        { kind: "save", row: row.id, version: row.version, message },
        parts,
        message,
      );
    } catch (error) {
      setError(errorMessage(error));
    }
  }
  return {
    data,
    error,
    enabled,
    busy,
    perform,
    save,
    editing: (row: QueueRow) =>
      row.editing && edits.get(row.id) === row.version,
    mode,
    during: ready && active ? { primary, enabled, send } : undefined,
    stop:
      data && active && writer === "acp"
        ? () => void perform({ kind: "stop" })
        : undefined,
  };
}
export type SessionQueue = ReturnType<typeof useSessionQueue>;
