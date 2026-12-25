import { createContext, useContext } from "react";
import { getRootOpeningEpoch, useSpace } from "@/features/space";
import {
  documentFormatFromPath,
  documentHasInlinePreview,
} from "@/features/document";
import { mediaFormatFromPath } from "@/features/media";
import { pathKey } from "@/shared/lib/local-paths";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type {
  SessionFileSelector,
  SessionSourceIntent,
  SessionSourceReference,
} from "@/platform/content-source/content-source-api";
import type { AgentSessionKeyDto } from "../api/chat";
import { useSessionExecution } from "../../hooks/session-execution-context";
import type { Attachment } from "../model/attachments";

/** Captured execution source (not the active artifact route). */
export interface SessionFileOrigin {
  assignment?: string;
  intent: Omit<SessionSourceIntent, "reference">;
  openingEpoch: number;
  /** The existing device-local chat carve-out never applies to a linked host. */
  remote: boolean;
  /** Same-machine prepared owner; physical path does not imply device access. */
  hostOwned?: boolean;
  /** Exact linked local source can offer the same native intent as active local. */
  hostNativeOpen?: boolean;
}

export const SessionFileProjectContext = createContext<string | null>(null);

export function useSessionFileOrigin(
  session: AgentSessionKeyDto | null,
): SessionFileOrigin | null {
  const project = useSpace((state) => state.activeRootPath);
  const linked = useSessionExecution();
  const sessionProject = useContext(SessionFileProjectContext);
  if (
    !session ||
    !(session.projectPath ?? sessionProject ?? linked?.projectPath ?? project)
  )
    return null;
  const projectPath = (session.projectPath ??
    sessionProject ??
    linked?.projectPath ??
    project)!;
  const { agent, namespace, sessionId, lease } = session;
  return {
    ...(session.assignment && { assignment: session.assignment }),
    intent: {
      projectPath,
      session: { agent, namespace, sessionId },
      ...(lease ? { lease, expectedParticipant: linked?.participantId } : {}),
    },
    openingEpoch: getRootOpeningEpoch(),
    hostOwned: isHostOwnedProject(projectPath) || linked?.hostNativeOpen === true,
    hostNativeOpen: linked?.hostNativeOpen === true && Boolean(lease) && linked.lease === lease && linked.projectPath === projectPath,
    remote:
      Boolean(lease || linked) ||
      projectPath !== project ||
      isRemoteCopyKey(projectPath) ||
      isRemoteCopyKey(sessionId),
  };
}

/** Presentation reads and native actions use the same captured linked
 * admission. A displayed attachment cannot renew a stale execution source. */
export function sessionExecutionCurrent(
  linked: ReturnType<typeof useSessionExecution>,
  session: AgentSessionKeyDto | null,
  intent?: SessionSourceIntent,
): boolean {
  if (!linked) return true;
  if (!linked.available || !linked.lease) return false;
  return intent
    ? intent.lease === linked.lease &&
        intent.projectPath === linked.projectPath &&
        intent.expectedParticipant === linked.participantId
    : session?.lease === linked.lease &&
        (!session.projectPath || session.projectPath === linked.projectPath);
}

export function sessionFileAttachment(
  origin: SessionFileOrigin,
  attachment: Attachment,
  reference: SessionSourceReference,
): Attachment {
  if (origin.assignment && reference.kind === "activity") {
    reference = { ...reference, item: { ...reference.item, assignment: origin.assignment } };
  }
  return {
    ...attachment,
    source: attachment.source === "retained" ? "retained" : "session",
    sessionFile: { ...origin.intent, reference },
    openingEpoch: origin.openingEpoch,
    ...(origin.hostNativeOpen ? { hostNativeOpen: true } : {}),
  };
}

export function observedAttachment(
  origin: SessionFileOrigin,
  itemId: string,
  selector: SessionFileSelector,
  path: string,
  name: string,
): Attachment {
  return sessionFileAttachment(
    origin,
    { path, name },
    { kind: "activity", item: { itemId, selector } },
  );
}

export const SessionFileObservationContext = createContext<{
  origin: SessionFileOrigin;
  itemId: string;
} | null>(null);
export function useSessionFileObservation() {
  return useContext(SessionFileObservationContext);
}

/** Determine presentation only; resolution and actual evidence are host-owned. */
export function observedPathLike(literal: string): boolean {
  const value = literal
    .trim()
    .replace(/(?:#L\d+(?:-L\d+)?|:\d+(?::\d+|-\d+)?)$/, "");
  if (/^file:\/\//i.test(value) || /^[a-z]:[\\/]/i.test(value)) return true;
  if (
    !value ||
    /^[a-z][a-z0-9+.-]*:/i.test(value) ||
    value.startsWith("#") ||
    /^[\\/]{2}/.test(value)
  )
    return false;
  return /[\\/]/.test(value) || /\.[a-z0-9]{1,12}(?:[#:]|$)/i.test(value);
}

/** Keep current local project artifact navigation and unsupported local
 * formats/folders. Own session's ordinary files outside that project use
 * the exact shared source proof, never a fallback after a refusal. */
/** Preserve the existing in-project media layout when the owner moves from
 * embedded to the same-machine process. Outside files and external copies
 * keep their existing explicit guarded badge. */
export function showsHostMediaTile(origin: SessionFileOrigin | null, path: string): boolean {
  if (!origin?.hostOwned || origin.remote || !mediaFormatFromPath(path)) return false;
  const root = pathKey(origin.intent.projectPath).replace(/\/$/, "");
  return pathKey(path).startsWith(root + "/");
}

export function requiresSessionSource(
  origin: SessionFileOrigin | null,
  path: string,
): boolean {
  if (!origin) return false;
  if (origin.remote) return true;
  const root = pathKey(origin.intent.projectPath).replace(/\/$/, "");
  if (pathKey(path).startsWith(root + "/")) return false;
  // Prepared same-machine native open also needs the actual observation for
  // a non-previewable file or directory outside its registered project.
  if (origin.hostOwned) return true;
  const document = documentFormatFromPath(path);
  return !!(
    mediaFormatFromPath(path) ||
    (document && (document === "html" || documentHasInlinePreview(document)))
  );
}
