import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { SessionSourceIntent, SessionSourceReference } from "@/platform/content-source/content-source-api";
import type { TElement, Value } from "platejs";
import type {
  AgentMessageSegmentDto,
  AgentPromptPartDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import {
  isDrivePath,
  isNetworkPath,
  pathKey,
  withoutVerbatimPrefix,
} from "@/shared/lib/local-paths";

/**
 * A file in a draft or a user message (Stage 10 `04`, attachments): a link
 * by its absolute path, never a copy of the file.
 */
export interface Attachment {
  path: string;
  name: string;
  /** Explicit origin of a draft file. Retained references are history-only. */
  source?: "device" | "host" | "retained" | "session";
  sessionFile?: SessionSourceIntent;
  /** Explicit same-device source presentation; native still proves the observation. */
  hostNativeOpen?: boolean;
  openingEpoch?: number;
  sourceProject?:string;
}

export type AttachmentKind = "page" | "image" | "file" | "folder";

const IMAGE_EXTENSIONS = new Set([
  "png",
  "jpg",
  "jpeg",
  "gif",
  "webp",
  "svg",
  "avif",
  "heic",
  "bmp",
  "tiff",
]);

export function fileExtension(path: string): string {
  const name = fileName(path);
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
}

/**
 * What a badge shows by the path alone. A folder's path ends with its
 * separator, as the URI of a linked directory does (`02` C6), so a replayed
 * message shows it as a folder too.
 */
export function attachmentKind(path: string): AttachmentKind {
  if (/[\\/]$/.test(path)) return "folder";
  const extension = fileExtension(path);
  if (extension === "md") return "page";
  return IMAGE_EXTENSIONS.has(extension) ? "image" : "file";
}

export function fileName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
}

export function attachmentOf(path: string, name?: string, source?: Attachment["source"],sourceProject?:string): Attachment {
  return { path, name: name ?? fileName(path), ...(source ? { source } : {}),...(sourceProject?{sourceProject}:{}) };
}

/** A folder or a collection: its path ends with the separator. */
export function folderAttachment(path: string, name?: string, source?: Attachment["source"],sourceProject?:string): Attachment {
  const separator = path.includes("/") || !path.includes("\\") ? "/" : "\\";
  const folder = /[\\/]$/.test(path) ? path : path + separator;
  return attachmentOf(folder,name,source,sourceProject);
}

/** A draft as written: text and attachments in order. */
export type DraftPart =
  | { type: "text"; text: string }
  | { type: "attachment"; attachment: Attachment };

/** The Plate element of an attachment badge in the composer. */
export const ATTACHMENT_ELEMENT = "chat_attachment";

export interface AttachmentElement extends TElement {
  type: typeof ATTACHMENT_ELEMENT;
  path: string;
  name: string;
  source?: Attachment["source"];
  sourceProject?:string;
  children: [{ text: "" }];
}

export function attachmentElement(attachment: Attachment): AttachmentElement {
  return {
    type: ATTACHMENT_ELEMENT,
    path: attachment.path,
    name: attachment.name,
    ...(attachment.source ? { source: attachment.source } : {}),
    ...(attachment.sourceProject?{sourceProject:attachment.sourceProject}:{}),
    children: [{ text: "" }],
  };
}

/** Adjacent texts joined, empty ones dropped. */
export function normalizeDraftParts(parts: DraftPart[]): DraftPart[] {
  const normalized: DraftPart[] = [];
  for (const part of parts) {
    if (part.type === "text") {
      if (!part.text) continue;
      const last = normalized.at(-1);
      if (last?.type === "text") {
        normalized[normalized.length - 1] = {
          type: "text",
          text: last.text + part.text,
        };
        continue;
      }
    }
    normalized.push(part);
  }
  return normalized;
}

/** Nothing to send: no attachment and only blank text. */
export function isDraftBlank(parts: DraftPart[]): boolean {
  return parts.every(
    (part) => part.type === "text" && part.text.trim().length === 0,
  );
}

export function draftAttachments(parts: DraftPart[]): Attachment[] {
  return parts.flatMap((part) =>
    part.type === "attachment" ? [part.attachment] : [],
  );
}

/** The one-block editor value of a draft; inline badges sit between texts. */
export function draftValue(parts: DraftPart[]): Value {
  const children: Value[number]["children"] = [];
  for (const part of normalizeDraftParts(parts)) {
    if (part.type === "text") {
      // The empty text after a badge takes the next text.
      if (children.at(-1)?.text === "") children.pop();
      children.push({ text: part.text });
    } else {
      if (children.length === 0) children.push({ text: "" });
      children.push(attachmentElement(part.attachment));
      children.push({ text: "" });
    }
  }
  if (children.length === 0) children.push({ text: "" });
  return [{ type: "p", children }];
}

/**
 * The draft an editor value holds. An open mention search is not part of
 * it: its query lives in the combobox until a choice inserts a badge.
 */
export function draftParts(value: Value): DraftPart[] {
  const parts: DraftPart[] = [];
  value.forEach((block, index) => {
    if (index > 0) parts.push({ type: "text", text: "\n" });
    for (const child of block.children) {
      if (typeof child.text === "string") {
        parts.push({ type: "text", text: child.text });
      } else if (
        child.type === ATTACHMENT_ELEMENT &&
        typeof child.path === "string" &&
        typeof child.name === "string"
      ) {
        parts.push({
          type: "attachment",
          attachment: attachmentOf(child.path, child.name, child.source === "device" || child.source === "host" || child.source === "session" || child.source === "retained" ? child.source : undefined,typeof child.sourceProject==="string"?child.sourceProject:undefined),
        });
      }
    }
  });
  return normalizeDraftParts(parts);
}

/** The prompt of a draft: text and file links in the order they were typed. */
export function promptParts(parts: DraftPart[]): AgentPromptPartDto[] {
  return normalizeDraftParts(parts).map((part) =>
    part.type === "text"
      ? { type: "text", text: part.text }
      : { type: "file", path: part.attachment.path, name: part.attachment.name },
  );
}

/** A part of a user message as the timeline shows it. */
export type MessagePart =
  | { type: "text"; text: string }
  | { type: "attachment"; attachment: Attachment }
  /** An image the agent replayed without a file. */
  | { type: "image"; name: string | null };

/** `[@name](file://…)`: how Claude Code and Codex adapters replay a link. */
const REPLAYED_LINK = /\[@([^\]\n]+)\]\((file:\/\/[^)\s]+)\)/g;

/** A file alone can have a nonempty projected label. Never use the
 * bounded segments to assemble the text of a long message. */
export function hasUserMessageText(
  segments: AgentMessageSegmentDto[],
  text: string,
): boolean {
  let rest = text.replace(REPLAYED_LINK, "").trimStart();
  for (const segment of segments) {
    if (segment.type !== "link") continue;
    const label = `@${segment.name}`;
    if (!rest.startsWith(label)) break;
    rest = rest.slice(label.length).trimStart();
  }
  return rest.length > 0;
}

/**
 * The parts of a user message: its segments, or its text when it has
 * none; links the adapter replayed as text become badges again, anything
 * unrecognized stays text. An image right after the badge of its own image
 * file is that badge: the prompt sent both the link and the image.
 */
export function messageParts(
  segments: AgentMessageSegmentDto[],
  text: string,
  remote = false,
  observe?: (attachment: Attachment, reference: SessionSourceReference) => Attachment,
  itemId?: string,
): MessagePart[] {
  if (segments.length === 0) return textParts(text, remote, observe, itemId);
  const parts: MessagePart[] = [];
  for (const segment of segments) {
    if (segment.type === "text") {
      parts.push(...textParts(segment.text, remote, observe, itemId));
      continue;
    }
    if (segment.uri?.startsWith("svode-session-attachment:")) {
      const previous = parts.at(-1);
      if (segment.type === "image" && previous?.type === "attachment" && previous.attachment.path === segment.uri) continue;
      const attachment = attachmentOf(segment.uri, segment.name ?? undefined, "retained");
      parts.push({ type: "attachment", attachment: observe ? observe(attachment, { kind: "custody", reference: segment.uri }) : attachment });
      continue;
    }
    if (segment.type === "image" && parts.at(-1)?.type === "attachment" &&
      attachmentKind((parts.at(-1) as Extract<MessagePart, { type: "attachment" }>).attachment.name) === "image" &&
      segment.uri == null) continue;
    if (observe && itemId && segment.uri && (remote || segment.uri.startsWith("file://")) &&
      (isRemoteCopyKey(segment.uri) || segment.uri.startsWith("file://"))) {
      const attachment = attachmentOf(remote ? segment.uri : fileUriToPath(segment.uri) ?? segment.uri, segment.name ?? undefined);
      parts.push({ type: "attachment", attachment: observe(attachment, {
        kind: "activity", item: { itemId, selector: { kind: "user_link", uri: segment.uri } },
      }) });
      continue;
    }
    const path = !remote && segment.uri ? fileUriToPath(segment.uri) : null;
    if (path) {
      parts.push({
        type: "attachment",
        attachment: attachmentOf(path, segment.name ?? undefined),
      });
    } else if (segment.type === "image") {
      const previous = parts.at(-1);
      const ofPrevious =
        previous?.type === "attachment" &&
        attachmentKind(previous.attachment.source === "retained" || previous.attachment.source === "session" ? previous.attachment.name : previous.attachment.path) === "image";
      if (!ofPrevious) parts.push({ type: "image", name: segment.name });
    } else {
      parts.push({ type: "text", text: `@${segment.name}` });
    }
  }
  return parts;
}

function textParts(text: string, remote = false, observe?: (attachment: Attachment, reference: SessionSourceReference) => Attachment, itemId?: string): MessagePart[] {
  if (remote && !observe) {
    return text ? [{ type: "text", text }] : [];
  }
  const parts: MessagePart[] = [];
  let last = 0;
  for (const match of text.matchAll(REPLAYED_LINK)) {
    const path = observe && remote ? match[2] : fileUriToPath(match[2]);
    if (!path) continue;
    if (match.index > last) {
      parts.push({ type: "text", text: text.slice(last, match.index) });
    }
    parts.push({
      type: "attachment",
      attachment: observe && itemId ? observe(attachmentOf(path, decodedName(match[1])), {
        kind: "activity", item: { itemId, selector: { kind: "user_link", uri: match[2] } },
      }) : attachmentOf(path, decodedName(match[1])),
    });
    last = match.index + match[0].length;
  }
  if (last < text.length) parts.push({ type: "text", text: text.slice(last) });
  return parts;
}

/** Claude Code replays a name percent-encoded, as in its URI. */
function decodedName(name: string): string {
  try {
    return decodeURIComponent(name);
  } catch {
    return name;
  }
}

/**
 * The absolute path of a local `file://` URI, or null for any other URI;
 * a URI of a network share, by its host or its path, is not local.
 */
export function fileUriToPath(uri: string): string | null {
  if (!uri.startsWith("file://")) return null;
  let path: string;
  try {
    path = decodeURIComponent(uri.slice("file://".length));
  } catch {
    return null;
  }
  if (path.startsWith("localhost/")) path = path.slice("localhost".length);
  if (!path.startsWith("/") || isNetworkPath(path)) return null;
  // `file:///C:/work/a.md` names a Windows drive path.
  return /^\/[A-Za-z]:[\\/]/.test(path) ? path.slice(1) : path;
}

/** Where a file lies in the project: its Space and its path in that Space. */
export interface AttachmentLocation {
  spaceId: string;
  spacePath: string;
  /** Relative to the Space root. */
  path: string;
}

/**
 * The innermost Space of `spaces` that holds `path`, or null for a file
 * outside the project. A Windows path matches its Space whatever its case
 * and separators; the path in the Space is `/`-separated.
 */
export function locateAttachment(
  path: string,
  spaces: readonly { id: string; path: string }[],
): AttachmentLocation | null {
  const local = withoutVerbatimPrefix(path);
  const key = pathKey(local);
  let found: AttachmentLocation | null = null;
  for (const space of spaces) {
    const root = space.path.replace(/[\\/]+$/, "");
    const rootKey = pathKey(root);
    if (!key.startsWith(`${rootKey}/`)) continue;
    if (found && found.spacePath.length >= root.length) continue;
    const relative = local.slice(withoutVerbatimPrefix(root).length + 1);
    found = {
      spaceId: space.id,
      spacePath: root,
      path: isDrivePath(local) ? relative.replace(/\\/g, "/") : relative,
    };
  }
  return found;
}

/**
 * Walk the bounded segment prefix only to locate synthetic @labels in the
 * complete, versioned text. The remainder may be much longer than the prefix.
 * URI candidates still require a project-scoped check before entering a draft.
 */
export function forkCandidates(
  segments: AgentMessageSegmentDto[],
  text: string,
): (string | { path: string; name: string })[] {
  const candidates: (string | { path: string; name: string })[] = [];
  function appendText(value: string) {
    let start = 0;
    for (const match of value.matchAll(REPLAYED_LINK)) {
      candidates.push(value.slice(start, match.index));
      const path = fileUriToPath(match[2]);
      if (path) candidates.push({ path, name: decodedName(match[1]) });
      start = match.index + match[0].length;
    }
    candidates.push(value.slice(start));
  }

  let start = 0;
  let offset = 0;
  let previousLink: string | null = null;
  for (const segment of segments) {
    if (segment.type === "text") {
      if (!text.startsWith(segment.text, offset)) break;
      offset += segment.text.length;
      previousLink = null;
      continue;
    }
    const path = segment.uri && fileUriToPath(segment.uri);
    if (segment.type === "image" && (!path || path === previousLink)) continue;
    appendText(text.slice(start, offset));
    if (segment.type === "link") {
      const label = `@${segment.name}`;
      if (text.startsWith(label, offset)) offset += label.length;
    }
    start = offset;
    if (path) candidates.push({ path, name: segment.name ?? fileName(path) });
    previousLink = path;
  }
  appendText(text.slice(start));
  return candidates;
}
