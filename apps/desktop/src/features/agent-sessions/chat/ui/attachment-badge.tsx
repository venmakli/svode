import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useRef, useState } from "react";
import { File, FileText, FileX, Folder, Image } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import {
  HoverCard,
  HoverCardContent,
  HoverCardTrigger,
} from "@/components/ui/hover-card";
import { cn } from "@/shared/lib/utils";
import {
  recheckAttachments,
  useAttachmentAvailable,
  useAttachmentPreview,
} from "../hooks/use-attachment-preview";
import { useOpenAttachment } from "../hooks/use-attachment-opener";
import {
  attachmentKind,
  fileExtension,
  type Attachment,
  type AttachmentKind,
} from "../model/attachments";
import * as m from "@/paraglide/messages.js";

/**
 * An attachment in the composer or a user message, or an object agent text
 * names: icon and name. Hover previews it, a click opens it; a file that
 * is gone is marked and opens nothing.
 */
export function AttachmentBadge({
  attachment,
  variant = "secondary",
  className,
  onOpen,
}: {
  attachment: Attachment;
  variant?: "secondary" | "outline";
  className?: string;
  /**
   * How the owner of the text opens it; without it the app shell opens it
   * by the badge rule.
   */
  onOpen?: () => void;
}) {
  const hoverCard = useBadgeHoverCard();
  const available = useAttachmentAvailable(attachment.path, attachment.source, attachment.sourceProject);
  const openAttachment = useOpenAttachment();
  const kind = attachmentKind(attachment.sessionFile || attachment.source === "retained" ? attachment.name : attachment.path);
  const missing = available === false;
  const hostFile = !attachment.sessionFile && (attachment.source === "retained" || isRemoteCopyKey(attachment.path));
  const Icon = missing ? FileX : KIND_ICONS[kind];

  return (
    <HoverCard
      open={hoverCard.open}
      onOpenChange={hoverCard.onOpenChange}
      openDelay={300}
    >
      <HoverCardTrigger asChild>
        <Badge
          asChild
          variant={variant}
          className={cn(
            "mx-0.5 h-5 max-w-56 cursor-pointer align-middle font-normal",
            missing && "cursor-default text-muted-foreground line-through",
            className,
          )}
        >
          <button
            type="button"
            aria-label={
              missing
                ? m.sessions_chat_attachment_unavailable_label({
                    name: attachment.name,
                  })
                : attachment.name
            }
            {...hoverCard.triggerProps}
            aria-disabled={hostFile || missing}
            onClick={() => {
              if (hostFile || available === false) return;
              if (onOpen) onOpen();
              else if (openAttachment) openAttachment(attachment);
              else return;
              hoverCard.dismiss();
            }}
          >
            <Icon data-icon="inline-start" />
            <span className="truncate">{attachment.name}</span>
          </button>
        </Badge>
      </HoverCardTrigger>
      <HoverCardContent className="w-72" align="start">
        {hoverCard.open && (
          <AttachmentPreviewCard
            attachment={attachment}
            kind={kind}
            missing={missing}
          />
        )}
      </HoverCardContent>
    </HoverCard>
  );
}

/**
 * The hover card of a badge. Once the badge opened what it names, the card
 * closes and stays shut, even when its pending open fires or the click
 * focuses the badge, until the pointer has left the badge and focus has
 * left it too: the opened surface may cover a pointer that has not moved.
 */
function useBadgeHoverCard() {
  const [open, setOpen] = useState(false);
  const pointerInside = useRef(false);
  const focused = useRef(false);
  const dismissed = useRef(false);

  const release = () => {
    if (!pointerInside.current && !focused.current) dismissed.current = false;
  };

  return {
    open,
    onOpenChange(next: boolean) {
      if (next && dismissed.current) return;
      setOpen(next);
      if (next) recheckAttachments();
    },
    dismiss() {
      setOpen(false);
      if (pointerInside.current || focused.current) dismissed.current = true;
    },
    triggerProps: {
      onPointerEnter() {
        pointerInside.current = true;
      },
      onPointerLeave() {
        pointerInside.current = false;
        release();
      },
      onFocus() {
        focused.current = true;
      },
      onBlur() {
        focused.current = false;
        release();
      },
    },
  };
}

/** An image the agent replayed without a file: nothing to open. */
export function ImageMark({ name }: { name: string | null }) {
  return (
    <Badge variant="outline" className="mx-0.5 align-middle font-normal">
      <Image data-icon="inline-start" />
      {name ?? m.sessions_chat_attachment_image()}
    </Badge>
  );
}

const KIND_ICONS: Record<AttachmentKind, typeof File> = {
  page: FileText,
  image: Image,
  file: File,
  folder: Folder,
};

function AttachmentPreviewCard({
  attachment,
  kind,
  missing,
}: {
  attachment: Attachment;
  kind: AttachmentKind;
  missing: boolean;
}) {
  const preview = useAttachmentPreview(attachment, !missing);
  return (
    <div className="flex flex-col gap-2 text-sm">
      {preview.state === "image" && (
        <img
          src={preview.url}
          alt={attachment.name}
          className="max-h-40 w-full rounded-md object-contain"
        />
      )}
      <div className="flex min-w-0 flex-col gap-0.5">
        <span className="truncate font-medium">
          {preview.state === "page" && preview.page.title
            ? preview.page.title
            : attachment.name}
        </span>
        {preview.state === "page" &&
          preview.page.lines.map((line, index) => (
            <span key={index} className="line-clamp-2 text-muted-foreground">
              {line}
            </span>
          ))}
        <span className="truncate text-xs text-muted-foreground">
          {attachment.source === "retained" ? m.sessions_chat_attachment_retained() : attachment.sessionFile ? attachment.name : attachment.path}
        </span>
        <span className="text-xs text-muted-foreground">
          {missing
            ? m.sessions_chat_attachment_unavailable()
            : kindLabel(kind, attachment.sessionFile || attachment.source === "retained" ? attachment.name : attachment.path)}
        </span>
      </div>
    </div>
  );
}

function kindLabel(kind: AttachmentKind, path: string): string {
  if (kind === "page") return m.sessions_chat_attachment_page();
  if (kind === "image") return m.sessions_chat_attachment_image();
  if (kind === "folder") return m.sessions_chat_attachment_folder();
  const extension = fileExtension(path);
  return extension
    ? m.sessions_chat_attachment_file_type({ type: extension.toUpperCase() })
    : m.sessions_chat_attachment_file();
}
