import * as m from "@/paraglide/messages.js";
import type {
  QueueReason,
  QueueRow,
  QueueMessage,
} from "@/platform/agent-runtime/agent-queue";
import { attachmentOf, type DraftPart, promptParts } from "./attachments";

export type DuringTurn = "steer" | "enqueue" | "replace";

export function queueReason(reason: QueueReason): string {
  switch (reason.kind) {
    case "turn":
      switch (reason.reason) {
        case "max_tokens":
        case "max_turn_requests":
          return m.sessions_queue_limit();
        case "cancelled":
          return m.sessions_queue_stopped();
        case "refusal":
          return m.sessions_queue_refused();
        case "interrupted":
          return m.sessions_queue_interrupted();
        default:
          return m.sessions_queue_error();
      }
    case "access_lost":
      return m.sessions_queue_access_lost();
    case "writer_lost":
      return m.sessions_queue_writer_lost();
    case "editor_lost":
      return m.sessions_queue_editor_lost();
    case "send_failed":
      return m.sessions_queue_send_failed();
    case "unconfirmed":
      return m.sessions_queue_unconfirmed();
    case "unsupported":
      return m.sessions_queue_unsupported();
    case "prompt_required":
      return m.sessions_queue_prompt_required();
    case "refused":
      return m.sessions_queue_refused();
    case "cancel_timeout":
      return m.sessions_queue_cancel_timeout();
    case "stopped":
      return m.sessions_queue_stopped();
    default:
      return m.sessions_queue_stale();
  }
}

export function queueParts(row: QueueRow): DraftPart[] {
  return row.message.parts.map((part) =>
    part.type === "text"
      ? part
      : {
          type: "attachment",
          attachment:
            part.type === "file"
              ? attachmentOf(part.path, part.name, "host")
              : attachmentOf(String(part.slot), part.name, "retained"),
        },
  );
}

// Device uploads are owned as a single server attempt. A slot is a reference,
// never a device path. Preserve it across text edits without uploading again.
export function editedMessage(
  parts: DraftPart[],
  original: QueueMessage,
): QueueMessage {
  const slots = original.parts.filter((p) => p.type === "device");
  const kept = parts.filter(
    (p) => p.type === "attachment" && p.attachment.source === "retained",
  );
  if (kept.length === 0)
    return { parts: promptParts(parts), mark: original.mark };
  if (slots.length !== kept.length) throw new Error(m.sessions_queue_files());
  return {
    mark: original.mark,
    attempt: original.attempt,
    parts: parts.flatMap<QueueMessage["parts"][number]>((part) => {
      if (part.type !== "attachment" || part.attachment.source !== "retained")
        return promptParts([part]);
      const file = slots.find(
        (f) =>
          String(f.slot) === part.attachment.path &&
          f.name === part.attachment.name,
      );
      if (!file) throw new Error(m.sessions_queue_files());
      return [file];
    }),
  };
}
