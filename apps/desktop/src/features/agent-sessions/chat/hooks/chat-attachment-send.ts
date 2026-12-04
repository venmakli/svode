import { useCallback, useSyncExternalStore } from "react";
import {
  checkChatAttachments,
  sendChatAttachments,
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
} from "@/platform/runtime/client";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import * as m from "@/paraglide/messages.js";
import type { AgentSessionKeyDto, AgentSettingValueDto, AgentTurnMarkDto } from "../api/chat";
import { attachmentKind, normalizeDraftParts, type DraftPart } from "../model/attachments";
import {
  endDraftSend, readComposerDraft, updateComposerDraft,
  type AttachmentSendKey,
} from "../model/composer";

export type AttachmentOutcome =
  | { status: "accepted"; session: AgentSessionKeyDto; sessionId: string; turnId: string }
  | { status: "not_sent"; reason: string }
  | { status: "unknown" | "pending" };

type Target = { kind: "new"; agent: string; cwd: string } | { kind: "existing"; session: AgentSessionKeyDto };
type Part =
  | { type: "text"; text: string }
  | { type: "host" | "device"; path: string; name: string };

export function attachmentSendParts(parts: DraftPart[], projectPath: string | null): Part[] | null {
  if (!projectPath || !isRemoteCopyKey(projectPath)) return null;
  let device = false;
  const result: Part[] = normalizeDraftParts(parts).map((part) => {
    if (part.type === "text") return part;
    const { path, name, source } = part.attachment;
    if (source === "retained") throw new Error(m.sessions_chat_attachment_transfer_failed());
    if (source === "device" && isRemoteCopyKey(path)) throw new Error(m.sessions_chat_attachment_source_unavailable());
    if (source === "host" || isRemoteCopyKey(path)) return { type: "host", path, name };
    if (attachmentKind(path) === "folder") throw new Error(m.sessions_chat_device_folder_refused());
    device = true;
    return { type: "device", path, name };
  });
  return device ? result : null;
}

interface Progress {
  phase: "uploading" | "sending" | "checking";
  sentBytes: number;
  totalBytes: number;
}
interface Flight {
  controller: AbortController;
  progress: Progress;
}
const flights = new Map<string, Flight>();
const listeners = new Map<string, Set<() => void>>();
const update = (key: string) => { for (const listener of listeners.get(key) ?? []) listener(); };
function subscribe(key: string, listener: () => void) {
  const set = listeners.get(key) ?? new Set();
  set.add(listener);
  listeners.set(key, set);
  return () => { set.delete(listener); if (!set.size) listeners.delete(key); };
}
export function useAttachmentSendProgress(key: string) {
  const follow = useCallback((listener: () => void) => subscribe(key, listener), [key]);
  const read = useCallback(() => flights.get(key)?.progress ?? null, [key]);
  const progress = useSyncExternalStore(follow, read);
  return { progress, cancel: () => flights.get(key)?.controller.abort() };
}
export async function runAttachmentSend(
  key: string,
  projectPath: string,
  copySession: number | undefined,
  target: Target,
  parts: Part[],
  settings: AgentSettingValueDto[],
  hold: number | null,
  mark: AgentTurnMarkDto | null | undefined,
  previousTurnId: string | null,
): Promise<AttachmentOutcome> {
  const attempt = crypto.randomUUID();
  const controller = new AbortController();
  const flight: Flight = { controller, progress: { phase: "uploading", sentBytes: 0, totalBytes: 0 } };
  flights.set(key, flight);
  updateComposerDraft(key, { sending: { previousTurnId, attachment: { projectPath, attempt } }, notSent: false });
  update(key);
  try {
    return await sendChatAttachments<AttachmentOutcome, Progress>(
      { projectPath, attempt, intent: { target, parts, settings, hold, mark: mark ?? null } },
      copySession,
      (progress) => { if (flights.get(key) === flight) { flight.progress = progress; update(key); } },
      controller.signal,
    );
  } catch (error) {
    if (error instanceof RuntimeCopySupersededError ||
        error instanceof RuntimeCapabilityUnavailableError ||
        (error instanceof RemoteRuntimeActionError && error.cause && typeof error.cause === "object" &&
          "class" in error.cause && error.cause.class === "remote_capability_unavailable")) {
      return { status: "not_sent", reason: error.message };
    }
    // The persisted key remains available even if IPC/the renderer vanished.
    return { status: "unknown" };
  } finally {
    if (flights.get(key) === flight) { flights.delete(key); update(key); }
  }
}

/** Preserve the original payload independently of text typed while sending. */
export function holdUnknownAttachmentSend(key: string) {
  const after = endDraftSend(key, { parts: [] }).parts;
  updateComposerDraft(key, (draft) => {
    const pending = draft.sending?.attachment;
    if (!pending || !draft.sending) return draft;
    return {
      ...draft,
      sending: { ...draft.sending, attachment: { ...pending, afterParts: normalizeDraftParts([...(pending.afterParts ?? []), ...after]) } },
      notSent: false,
    };
  });
}
export async function checkAttachmentSend(key: string): Promise<{ pending: AttachmentSendKey; outcome: AttachmentOutcome } | null> {
  const pending = readComposerDraft(key)?.sending?.attachment;
  if (!pending || flights.has(key)) return null;
  const flight: Flight = { controller: new AbortController(), progress: { phase: "checking", sentBytes: 0, totalBytes: 0 } };
  flights.set(key, flight);
  update(key);
  try {
    const outcome = await checkChatAttachments<AttachmentOutcome>(pending.projectPath, pending.attempt).catch(() => ({ status: "unknown" } as const));
    if (readComposerDraft(key)?.sending?.attachment?.attempt !== pending.attempt) return null;
    return { pending, outcome };
  } finally {
    if (flights.get(key) === flight) { flights.delete(key); update(key); }
  }
}
export function attachmentRefusal(reason: string): string {
  switch (reason) {
    case "attachment_cancelled": return m.sessions_chat_attachment_cancelled();
    case "attachment_source_unavailable": return m.sessions_chat_attachment_source_unavailable();
    case "attachment_transfer_interrupted":
    case "attachment_transfer_failed":
    case "attachment_send_refused": return m.sessions_chat_attachment_transfer_failed();
    default: return reason;
  }
}
