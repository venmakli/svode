import {useSessionExecution} from "../../hooks/session-execution-context";
import { useState, type ClipboardEvent } from "react";
import { File, FileText, HardDrive, Plus, SquareSlash } from "lucide-react";
import { KEYS, type TComboboxInputElement } from "platejs";
import {
  PlateElement,
  type PlateEditor,
  type PlateElementProps,
} from "platejs/react";
import { toast } from "sonner";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  InlineCombobox,
  InlineComboboxContent,
  InlineComboboxEmpty,
  InlineComboboxGroup,
  InlineComboboxInput,
  InlineComboboxItem,
} from "@/components/ui/inline-combobox";
import { InputGroupButton } from "@/components/ui/input-group";
import { getSpaceSnapshot, useSpace } from "@/features/space";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  droppedPathAttachments,
  pickDiskFiles,
  readClipboardFilePaths,
  savePastedImage,
} from "../api/attachments";
import { useMentionTargets } from "../hooks/use-mention-targets";
import {
  attachmentElement,
  attachmentOf,
  fileUriToPath,
  type Attachment,
  type AttachmentElement,
} from "../model/attachments";
import { AttachmentBadge } from "./attachment-badge";
import { startCommand } from "./composer-commands";
import * as m from "@/paraglide/messages.js";

/** An attachment badge inside the composer field. */
export function AttachmentElementView(
  props: PlateElementProps<AttachmentElement>,
) {
  const { element } = props;
  return (
    <PlateElement {...props} as="span">
      <span contentEditable={false}>
        <AttachmentBadge
          attachment={attachmentOf(element.path,element.name,element.source,element.sourceProject)}
        />
      </span>
      {props.children}
    </PlateElement>
  );
}

/** Inserts badges where the cursor is, each followed by a space. */
export function insertAttachments(
  editor: PlateEditor,
  attachments: Attachment[],
) {
  if (attachments.length === 0) return;
  if (!editor.selection) editor.tf.select(editor.api.end([]));
  // The space goes in with its badge: at the end of the draft there is no
  // text after a new badge to move into until the editor normalizes.
  editor.tf.insertNodes(
    attachments.flatMap((attachment) => [
      attachmentElement(attachment),
      { text: " " },
    ]),
  );
}

/**
 * Gives the field focus before the caret moves or badges go in. Slate
 * focuses at once only while no change is pending; otherwise it retries
 * on a timer once the changes are applied, which can come before the field
 * renders the inserted badges and their spaces, and then fails to place
 * the caret in a node that is not in the page yet. Focused first, the
 * field shows the caret wherever the changes leave it as it renders them.
 */
function focusBeforeChanges(editor: PlateEditor) {
  editor.tf.focus();
}

/**
 * Inserts dropped badges (`08` R5): at the drop point over the field, else
 * at the field's caret, or at the end of the draft when the field did not
 * have focus. The field then has focus.
 */
export function insertDroppedAttachments(
  editor: PlateEditor,
  attachments: Attachment[],
  point: { x: number; y: number },
) {
  const field = editor.api.toDOMNode(editor);
  const ownerDocument = field?.ownerDocument ?? document;
  const target = ownerDocument.elementFromPoint?.(point.x, point.y) ?? null;
  const range =
    field && target && field.contains(target)
      ? editor.api.findEventRange({
          clientX: point.x,
          clientY: point.y,
          target,
        })
      : undefined;
  const focused = Boolean(field?.contains(ownerDocument.activeElement));
  focusBeforeChanges(editor);
  if (range) {
    editor.tf.select(range);
  } else if (!focused) {
    editor.tf.select(editor.api.end([]));
  }
  insertAttachments(editor, attachments);
}

/**
 * Opens the `@` search for pages and files at the cursor. The search input
 * takes focus itself: focusing the field as well would land after it and
 * close the search into a plain `@`.
 */
function startMention(editor: PlateEditor) {
  if (!editor.selection) editor.tf.select(editor.api.end([]));
  editor.tf.insertNodes({
    type: KEYS.mentionInput,
    trigger: "@",
    children: [{ text: "" }],
  });
}

/** The `@` search: pages by title and files of the project by name. */
export function MentionSearchElement(
  props: PlateElementProps<TComboboxInputElement>,
) {
  const { editor, element } = props;
  const artifactPath = useSpace((state) => state.activeRootPath);
  const execution=useSessionExecution();
  const projectPath=execution?(execution.available?execution.projectPath??null:null):artifactPath;
  const [query, setQuery] = useState("");
  const { targets, error } = useMentionTargets(projectPath,query,execution?.lease);

  return (
    <PlateElement {...props} as="span">
      <InlineCombobox
        element={element}
        trigger={typeof element.trigger === "string" ? element.trigger : "@"}
        filter={false}
        value={query}
        setValue={setQuery}
      >
        <InlineComboboxInput
          aria-label={m.sessions_chat_mention_search()}
          placeholder={m.sessions_chat_mention_search()}
          className="placeholder:text-muted-foreground"
        />
        <InlineComboboxContent>
          <InlineComboboxEmpty>
            {error ?? m.sessions_chat_mention_empty()}
          </InlineComboboxEmpty>
          <InlineComboboxGroup>
            {targets.map((target) => (
              <InlineComboboxItem
                key={target.attachment.path}
                value={target.attachment.path}
                label={target.attachment.name}
                className="h-auto min-h-[38px] items-center gap-2 py-1"
                onClick={() => insertAttachments(editor, [target.attachment])}
              >
                <span className="flex size-4 shrink-0 items-center justify-center text-muted-foreground">
                  {target.icon && target.icon !== "📄" ? (
                    <span className="text-sm leading-none">{target.icon}</span>
                  ) : target.kind === "page" ? (
                    <FileText className="size-4" />
                  ) : (
                    <File className="size-4" />
                  )}
                </span>
                <span className="flex min-w-0 flex-1 flex-col justify-center leading-none">
                  <span className="truncate text-sm leading-4">
                    {target.attachment.name}
                  </span>
                  <span className="truncate text-[11px] leading-3 text-muted-foreground">
                    {target.location}
                  </span>
                </span>
              </InlineComboboxItem>
            ))}
          </InlineComboboxGroup>
        </InlineComboboxContent>
      </InlineCombobox>
      {props.children}
    </PlateElement>
  );
}

/**
 * "+" in the composer field: a file from disk, a page or file of the
 * project, and a command of the agent when it declared some.
 */
export function AttachMenu({
  editor,
  disabled,
  commands,
  captureIntake,
}: {
  editor: PlateEditor;
  disabled: boolean;
  commands: boolean;
  captureIntake: () => () => boolean;
}) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <InputGroupButton
          size="icon-sm"
          variant="ghost"
          className="rounded-full"
          disabled={disabled}
          aria-label={m.sessions_chat_attach()}
        >
          <Plus />
        </InputGroupButton>
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="start"
        side="top"
        onCloseAutoFocus={(event) => event.preventDefault()}
      >
        <DropdownMenuItem
          onSelect={() => {
            const current = captureIntake();
            void pickDiskFiles().then((attachments) => {
              if (!current()) return;
              const caret = editor.selection;
              focusBeforeChanges(editor);
              if (!caret) editor.tf.select(editor.api.end([]));
              insertAttachments(editor, attachments);
            }).catch(() => toast.error(m.sessions_chat_attachment_source_unavailable()));
          }}
        >
          <HardDrive />
          {m.sessions_chat_attach_disk_file()}
        </DropdownMenuItem>
        <DropdownMenuItem
          // The search opens after the menu has given focus back.
          onSelect={() => window.setTimeout(() => startMention(editor))}
        >
          <FileText />
          {m.sessions_chat_attach_project()}
        </DropdownMenuItem>
        {commands && (
          <DropdownMenuItem
            onSelect={() => window.setTimeout(() => startCommand(editor))}
          >
            <SquareSlash />
            {m.sessions_chat_attach_command()}
          </DropdownMenuItem>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * Paste of files: a file copied in the file manager becomes a badge of the
 * original, an image without a path (a screenshot, an image from a
 * browser) is written to the system temp directory first. Text pastes as
 * usual.
 */
export function pasteAttachments(
  editor: PlateEditor,
  event: ClipboardEvent<HTMLDivElement>,
  current: () => boolean = () => true,
  selectedRemote?:boolean,
) {
  const data = event.clipboardData;
  const linked = data
    .getData("text/uri-list")
    .split(/\r?\n/)
    .flatMap((uri) => {
      const path = fileUriToPath(uri.trim());
      return path ? [attachmentOf(path, undefined, "device")] : [];
    });
  if (!data.types.includes("Files") && linked.length === 0) return;
  event.preventDefault();
  const remote = selectedRemote??isRemoteCopyKey(getSpaceSnapshot().activeRootPath);
  const images = Array.from(data.files).filter((file) =>
    file.type.startsWith("image/"),
  );
  const text = data.getData("text/plain");
  void (async () => {
    let attachments = (await readClipboardFilePaths().catch(() => [])).map(
      (path) => attachmentOf(path, undefined, "device"),
    );
    if (attachments.length === 0) attachments = linked;
    if (remote && attachments.length) {
      const result = await droppedPathAttachments(attachments.map(({path}) => path), true);
      if (!current()) return;
      if (!result.ok) {
        toast.error(result.folders ? m.sessions_chat_device_folder_refused() :
          m.sessions_chat_drop_unavailable({name: result.unavailable.join(", ")}));
        return;
      }
      attachments = result.attachments;
    }
    if (attachments.length === 0) {
      for (const image of images) {
        try {
          const path = await savePastedImage(image);
          attachments.push(attachmentOf(path, undefined, "device"));
        } catch (error) {
          toast.error(
            m.sessions_chat_paste_failed({
              message: error instanceof Error ? error.message : String(error),
            }),
          );
        }
      }
    }
    if (!current()) return;
    if (attachments.length > 0) {
      insertAttachments(editor, attachments);
    } else if (text) {
      editor.tf.insertText(text);
    }
  })();
}
