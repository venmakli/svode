import type {
  AgentActivityItemDto,
  AgentSessionSnapshotDto,
} from "../api/chat";
import {
  forkCandidates,
  isDraftBlank,
  normalizeDraftParts,
  type Attachment,
  type DraftPart,
} from "./attachments";

export type ForkMessage = Extract<
  AgentActivityItemDto,
  { kind: "user_message" | "agent_message" }
>;

export function forkReady(snapshot: AgentSessionSnapshotDto | null) {
  return Boolean(
    snapshot?.forkEpoch &&
    snapshot.writer === "acp" &&
    snapshot.connection === "ready" &&
    snapshot.turn.phase === "none" &&
    snapshot.turn.status.state === "idle" &&
    !snapshot.pending,
  );
}

/** null excludes an empty user prompt. An agent reply starts with an empty composer. */
export async function prepareFork(
  item: ForkMessage,
  text: string,
  project: string | null,
  admit: (
    project: string,
    path: string,
    name: string,
  ) => Promise<Attachment | null>,
): Promise<DraftPart[] | null> {
  if (item.kind === "agent_message") return [];
  const parts: DraftPart[] = [];
  for (const candidate of forkCandidates(item.segments, text)) {
    if (typeof candidate === "string") {
      parts.push({ type: "text", text: candidate });
    } else if (project) {
      const attachment = await admit(project, candidate.path, candidate.name);
      if (attachment) parts.push({ type: "attachment", attachment });
    }
  }
  return isDraftBlank(parts) ? null : normalizeDraftParts(parts);
}
