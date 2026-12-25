import {useSessionExecution} from "../../hooks/session-execution-context";
import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import { ArrowUp, Loader2, Square } from "lucide-react";
import { MentionInputPlugin, MentionPlugin } from "@platejs/mention/react";
import { SingleBlockPlugin, type Value } from "platejs";
import {
  createPlatePlugin,
  Plate,
  useEditorContainerRef,
  usePlateEditor,
  type PlateEditor,
} from "platejs/react";
import { Editor, EditorContainer } from "@/components/ui/editor";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
} from "@/components/ui/input-group";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import {
  DICTATION_KEY_CODE,
  RecordingRow,
  showsRecordingRow,
  VoiceInputButton,
} from "@/features/voice-input";
import { SystemDictationPlugin } from "@/features/editor/system-dictation";
import { isResourceDrag } from "@/features/space/resource-drag";
import { useSpace, getSpaceSnapshot } from "@/features/space";
import { getActiveCopySession,isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useAttachmentSendProgress } from "../hooks/chat-attachment-send";
import { TurnActions } from "./turn-actions";
import type { SessionQueue } from "../hooks/use-session-queue";
import { isMacKeyboardPlatform, matchesPhysicalShortcut } from "@/shared/lib/keyboard-shortcuts";
import { cn } from "@/shared/lib/utils";
import {
  ATTACHMENT_ELEMENT,
  draftParts,
  draftValue,
  isDraftBlank,
  type DraftPart,
} from "../model/attachments";
import type { AgentSessionCommandDto } from "../api/chat";
import { takeEscape } from "@/shared/lib/escape-key";
import { isKeyTaken } from "../../lib/session-content";
import { composerKeyAction } from "../model/composer";
import { useComposerDictation } from "../hooks/use-composer-dictation";
import {
  ComposerFieldContext,
  holdComposerFocus,
  releaseComposerFocus,
  useComposerFocusReturn,
  useDraftComposerFocusRequest,
  type ComposerFieldHandle,
} from "../hooks/use-composer-focus";
import {
  useComposerDropReceiver,
  type ComposerDropReceiver,
} from "../hooks/use-chat-drop";
import { COMMAND_PLUGINS, SessionCommandsPlugin } from "./composer-commands";
import { ComposerSendingPlugin, writeComposerField } from "./composer-sending";
import {
  AttachMenu,
  AttachmentElementView,
  insertDroppedAttachments,
  MentionSearchElement,
  pasteAttachments,
} from "./composer-attachments";
import * as m from "@/paraglide/messages.js";

const AttachmentPlugin = createPlatePlugin({
  key: ATTACHMENT_ELEMENT,
  node: { isElement: true, isInline: true, isVoid: true },
}).withComponent(AttachmentElementView);

const COMPOSER_PLUGINS = [
  // First, so its handlers see input before the other plugins.
  ComposerSendingPlugin,
  SingleBlockPlugin,
  AttachmentPlugin,
  MentionPlugin,
  MentionInputPlugin.withComponent(MentionSearchElement),
  ...COMMAND_PLUGINS,
  SystemDictationPlugin,
];

export interface ComposerProps {
  /** The draft's storage key; dictation delivers into it (`06`). */
  draftKey: string;
  /** Text and attachment badges in order. */
  parts: DraftPart[];
  onPartsChange: (parts: DraftPart[]) => void;
  onSend: () => void;
  onCheckAttachmentSend?: () => Promise<void>;
  /** Sends a completed ↑ through an existing session's draft. */
  onDictatedSend?: () => void;
  onStop: () => void;
  during?: SessionQueue["during"];
  running: boolean;
  cancelling: boolean;
  /** The prompt is on its way; the text stays until the runtime takes it. */
  sending: boolean;
  /** Sending is possible now: the agent and the writer allow it. */
  canSend: boolean;
  canStop?: boolean;
  placeholder: string;
  promptSuggestion?: string | null;
  /** Controls inside the field, left of the primary action. */
  controls?: ReactNode;
  /** The agent's slash commands; without them `/` is a plain character. */
  commands?: AgentSessionCommandDto[];
  autoFocus?: boolean;
  className?: string;
}

/**
 * The composer field (Stage 10 `04`): a small Plate editor with one root
 * block, so line breaks stay `\n` and nothing is rendered as markdown.
 * Attachments are inline badges where they were added: "+", an `@`
 * search, a paste or a drop on the session surface. Enter sends, Shift+Enter breaks the line, Enter that
 * ends an IME composition only ends it, and Esc stops a running turn.
 * The microphone dictates into the field; while it records, the recording
 * row takes the place of the bottom row and Esc cancels the recording.
 */
export function Composer({
  draftKey,
  parts,
  onPartsChange,
  onSend,
  onCheckAttachmentSend,
  onDictatedSend,
  onStop,
  during,
  running,
  cancelling,
  sending,
  canSend,
  canStop = true,
  placeholder,
  promptSuggestion,
  controls,
  commands = NO_COMMANDS,
  autoFocus = false,
  className,
}: ComposerProps) {
  const editor = usePlateEditor({
    plugins: COMPOSER_PLUGINS,
    value: draftValue(parts),
  });
  const rootRef = useRef<HTMLDivElement>(null);
  const fieldBoxRef = useRef<HTMLElement | null>(null);
  const partsKey = JSON.stringify(parts);
  const emittedRef = useRef(partsKey);
  const execution=useSessionExecution();
  const projectPath = useSpace((state) => state.activeRootPath);
  const copySession = getActiveCopySession();
  const intake = useRef<{ draftKey: string } | null>(null);
  useLayoutEffect(() => {
    intake.current = { draftKey };
    return () => { intake.current = null; };
  }, [draftKey,projectPath,copySession,sending,execution?.lease,execution?.address.machineId,execution?.address.projectId,execution?.targetAdmission]);
  const captureIntake = useCallback(() => {
    const origin = intake.current;
    return () => origin?.draftKey === draftKey && intake.current === origin
      && getSpaceSnapshot().activeRootPath === projectPath && getActiveCopySession() === copySession && !sending;
  }, [draftKey, projectPath, copySession, sending]);
  const attachmentTransfer = useAttachmentSendProgress(draftKey);
  const attachmentProgress = attachmentTransfer.progress;

  // While the text is sent the field keeps focus and takes no edits, and
  // what is typed waits for the send's end (DF-199). Set before the effects
  // below and before any input reaches the field.
  useLayoutEffect(() => {
    editor.setOption(ComposerSendingPlugin, "sending", sending);
    editor.setOption(ComposerSendingPlugin, "draftKey", draftKey);
  }, [draftKey, editor, sending]);

  // A draft changed outside the field — cleared after a send, restored
  // after one that did not reach the agent, with what was typed during the
  // send after it — replaces its content.
  useEffect(() => {
    if (partsKey === emittedRef.current) return;
    emittedRef.current = partsKey;
    const next = JSON.parse(partsKey) as DraftPart[];
    writeComposerField(editor, () => editor.tf.setValue(draftValue(next)));
    if (next.length > 0) editor.tf.select(editor.api.end([]));
  }, [partsKey, editor]);

  // A send holds focus for a composer that takes this one's place, as the
  // created session's after the first send of a new session draft or the
  // attached session's (DF-197). This field keeps focus through the send,
  // and once it is over the caret is at its end (DF-199).
  const sendingRef = useRef(sending);
  useEffect(() => {
    const sent = sendingRef.current && !sending;
    sendingRef.current = sending;
    if (sending) holdComposerFocus(draftKey, rootRef.current);
    if (!sent) return;
    releaseComposerFocus(draftKey);
    if (editor.api.isFocused()) editor.tf.select(editor.api.end([]));
  }, [draftKey, editor, sending]);

  const saveParts = (next: DraftPart[]) => {
    const key = JSON.stringify(next);
    if (key === emittedRef.current) return;
    emittedRef.current = key;
    onPartsChange(next);
  };
  const { dictation, sendAfterRef } = useComposerDictation(
    editor, rootRef, draftKey, saveParts, onDictatedSend,
  );
  useComposerDropReceiver(
    useMemo<ComposerDropReceiver | null>(
      () =>
        sending
          ? null
          : {
              insert: (attachments, point) => {
                if (captureIntake()()) insertDroppedAttachments(editor, attachments, point);
              },
            },
      [editor, sending, captureIntake],
    ),
  );
  const dictating = dictation.state.phase !== "idle";

  useEffect(() => {
    if (autoFocus) editor.tf.focus({ edge: "endEditor" });
  }, [autoFocus, editor]);

  // A Svode action put a request into the draft (Stage 11 1.10).
  const focusEnd = useCallback(() => {
    editor.tf.blur();
    editor.tf.focus({ edge: "endEditor" });
  }, [editor]);
  useDraftComposerFocusRequest(draftKey, focusEnd);

  useEffect(() => {
    editor.setOption(SessionCommandsPlugin, "commands", commands);
  }, [commands, editor]);

  // The controls inside the field give it focus, as the agent popover does
  // once it closes (DF-217).
  const field = useMemo<ComposerFieldHandle>(
    () => ({
      contains: (x, y) => {
        const box = fieldBoxRef.current?.getBoundingClientRect();
        return (
          box !== undefined &&
          x >= box.left &&
          x <= box.right &&
          y >= box.top &&
          y <= box.bottom
        );
      },
      focus: () => {
        // Slate ignores the blur of a read-only field and still counts it
        // focused, so it would not focus it again.
        editor.tf.blur();
        editor.tf.focus(editor.selection ? undefined : { edge: "endEditor" });
      },
    }),
    [editor],
  );

  const sendDisabled = isDraftBlank(parts) || !canSend || sending;
  const suggestion = canSend && !sending && !running && !dictating && parts.length === 0
    ? promptSuggestion
    : null;

  /**
   * The hotkey starts or stops dictation as ■; Esc cancels a recording
   * rather than the turn. True when the key was dictation's.
   */
  const dictationKey = (event: KeyboardEvent) => {
    if (matchesPhysicalShortcut(event, DICTATION_KEY_CODE, true)) {
      event.preventDefault();
      if (!sending) dictation.toggle();
      return true;
    }
    if (event.key === "Escape" && dictating && !isKeyTaken(event)) {
      takeEscape(event);
      dictation.cancel();
      return true;
    }
    return false;
  };

  // The field reads its handlers when keys and changes come, so a render of
  // the composer — as every update of a running turn — does not render it.
  const fieldEventsRef = useRef<FieldEvents | null>(null);
  useLayoutEffect(() => {
    fieldEventsRef.current = {
      onChange: (value) => saveParts(draftParts(value)),
      onKeyDown: (event) => {
        // Enter and Esc in an open `@` or `/` search choose or close
        // it first.
        // Before the editor's own handling, which takes some keys.
        if (dictationKey(event.nativeEvent)) return;
        if (isKeyTaken(event.nativeEvent)) return;
        const action = composerKeyAction(event.nativeEvent, running, Boolean(suggestion));
        if (action === "suggestion" && suggestion) {
          // A search input or a just-typed character may already be in Slate
          // before the corresponding draft update reaches React.
          const children = editor.children[0]?.children;
          if (
            event.nativeEvent.target !== document.activeElement ||
            editor.api.isComposing() ||
            !editor.api.isFocused() ||
            children?.length !== 1 ||
            children[0].text !== ""
          ) return;
          event.preventDefault();
          editor.tf.withNewBatch(() => {
            // An explicit position bypasses the @ and / combobox triggers.
            editor.tf.insertText(suggestion, { at: editor.api.end([]) });
            editor.tf.select(editor.api.end([]));
          });
        } else if (action === "send") {
          event.preventDefault();
          if (editor.api.isComposing() || event.repeat) return;
          if (running && during?.enabled && !sending && !isDraftBlank(parts) && !event.altKey) {
            if (!event.metaKey && !event.ctrlKey) during.send(during.primary);
            else if (event.metaKey === isMacKeyboardPlatform() && event.ctrlKey !== event.metaKey) {
              during.send("enqueue");
            }
          } else if (!running && !sendDisabled) onSend();
        } else if (action === "stop") {
          takeEscape(event.nativeEvent);
          if (canStop) onStop();
        }
      },
    };
  });
  const fieldEvents = useMemo<FieldEvents>(
    () => ({
      onChange: (value) => fieldEventsRef.current?.onChange(value),
      onKeyDown: (event) => fieldEventsRef.current?.onKeyDown(event),
    }),
    [],
  );

  // The first send of a new session still waits for its draft surface.
  useEffect(() => {
    if (sendAfterRef.current === null || sendAfterRef.current !== partsKey) return;
    sendAfterRef.current = null;
    if (!running && !sendDisabled) onSend();
  }, [onSend, partsKey, running, sendAfterRef, sendDisabled]);

  return (
    <InputGroup
      ref={rootRef}
      className={cn(
        // Looks the same in every state: a disabled send or attach button
        // does not dim the group, and the caret alone marks focus.
        "@container/composer h-auto flex-col items-stretch rounded-xl bg-background shadow-xs has-disabled:bg-background has-disabled:opacity-100 has-[[data-slot=input-group-control]:focus-visible]:border-input has-[[data-slot=input-group-control]:focus-visible]:ring-0 dark:has-disabled:bg-input/30",
        className,
      )}
      data-sending={sending || undefined}
      // Focus on the recording row's buttons.
      onKeyDown={(event) => dictationKey(event.nativeEvent)}
    >
      <ComposerField
        editor={editor}
        draftKey={draftKey}
        root={rootRef}
        boxRef={fieldBoxRef}
        sending={sending}
        placeholder={placeholder}
        suggestion={suggestion}
        captureIntake={captureIntake}
        events={fieldEvents}
      />
      <InputGroupAddon align="block-end" className="flex-wrap gap-1 pt-1">
        {showsRecordingRow(dictation.state) ? (
          <RecordingRow
            dictation={dictation}
            canSend={canSend && !running && !sending}
          />
        ) : (
          <>
        <AttachMenu
          editor={editor}
          disabled={sending}
          commands={commands.length > 0}
          captureIntake={captureIntake}
        />
        <ComposerFieldContext.Provider value={field}>
          {controls}
        </ComposerFieldContext.Provider>
        <div className="ms-auto flex min-w-0 flex-wrap items-center justify-end gap-1.5">
          {attachmentProgress ? (
            <>
              <span className="text-xs text-muted-foreground" role="status">
                {attachmentProgress.phase === "uploading"
                  ? m.sessions_chat_attachment_uploading({ progress: attachmentProgress.totalBytes ? Math.floor(attachmentProgress.sentBytes * 100 / attachmentProgress.totalBytes) : 0 })
                  : attachmentProgress.phase === "checking" ? m.sessions_chat_attachment_checking() : m.sessions_chat_sending()}
              </span>
              {attachmentProgress.phase !== "checking" && (
                <InputGroupButton variant="outline" size="sm" aria-label={m.sessions_chat_attachment_cancel()} onClick={attachmentTransfer.cancel}>
                  {m.sessions_chat_attachment_cancel()}
                </InputGroupButton>
              )}
            </>
          ) : onCheckAttachmentSend ? (
            <>
              <span className="text-xs text-muted-foreground" role="status">{m.sessions_chat_attachment_unknown()}</span>
              <InputGroupButton variant="outline" size="sm" aria-label={m.sessions_chat_attachment_check()} onClick={() => void onCheckAttachmentSend()}>
                {m.sessions_chat_attachment_check()}
              </InputGroupButton>
            </>
          ) : sending && (
            <span className="text-xs text-muted-foreground">
              {m.sessions_chat_sending()}
            </span>
          )}
          <VoiceInputButton dictation={dictation} disabled={sending} />
          {during && !sending && !isDraftBlank(parts) && <TurnActions action={during} focus={field.focus}/>}
          <PrimaryAction
            running={running}
            cancelling={cancelling}
            canStop={canStop}
            sending={sending}
            disabled={sendDisabled}
            onSend={onSend}
            onStop={onStop}
          />
        </div>
          </>
        )}
      </InputGroupAddon>
    </InputGroup>
  );
}

const NO_COMMANDS: AgentSessionCommandDto[] = [];

interface FieldEvents {
  onChange: (value: Value) => void;
  onKeyDown: (event: ReactKeyboardEvent<HTMLDivElement>) => void;
}

/**
 * The editor of the composer. Slate puts the page caret back where its own
 * selection is on every render, so a render between a click and its
 * reading of the click would move the caret: the field renders only when
 * what it shows changes, not on updates of a running turn (DF-197).
 */
const ComposerField = memo(function ComposerField({
  editor,
  draftKey,
  root,
  boxRef,
  sending,
  placeholder,
  suggestion,
  captureIntake,
  events,
}: {
  editor: PlateEditor;
  draftKey: string;
  root: RefObject<HTMLElement | null>;
  /** Takes the field's visible box: the editor's scroll container. */
  boxRef: RefObject<HTMLElement | null>;
  sending: boolean;
  placeholder: string;
  suggestion?: string | null;
  captureIntake: () => () => boolean;
  events: FieldEvents;
}) {
  const execution=useSessionExecution();
  const description = suggestion ? m.sessions_chat_prompt_suggestion({ text: suggestion }) : undefined;
  return (
    <Plate
      editor={editor}
      onChange={({ value }) => events.onChange(value)}
    >
      <FocusReturn draftKey={draftKey} root={root} />
      <EditorContainer className="max-h-60 min-h-0 overflow-y-auto">
        <Editor
          data-slot="input-group-control"
          variant="none"
          aria-label={m.sessions_chat_composer_label()}
          placeholder={suggestion ?? placeholder}
          aria-description={description}
          title={description}
          className={cn(
            "min-h-11 px-3 pt-3 pb-1 text-sm",
            suggestion && "**:data-slate-placeholder:truncate **:data-slate-placeholder:pe-6",
            sending && "text-muted-foreground",
          )}
          onPaste={(event) => pasteAttachments(editor,event,captureIntake(),execution?isRemoteCopyKey(execution.projectPath):undefined)}
          // Files and sidebar resources go to the session surface, which
          // inserts them as badges, rather than in as their text.
          onDrop={(event) => isResourceDrag(event.dataTransfer)}
          onKeyDown={events.onKeyDown}
        />
      </EditorContainer>
      {/* After the container, whose ref is set by the time it reads it. */}
      <FieldBox boxRef={boxRef} />
    </Plate>
  );
});

function FocusReturn({
  draftKey,
  root,
}: {
  draftKey: string;
  root: RefObject<HTMLElement | null>;
}) {
  useComposerFocusReturn(draftKey, root);
  return null;
}

function FieldBox({ boxRef }: { boxRef: RefObject<HTMLElement | null> }) {
  const container = useEditorContainerRef();
  useLayoutEffect(() => {
    boxRef.current = container.current;
  });
  return null;
}

function PrimaryAction({
  running,
  cancelling,
  canStop,
  sending,
  disabled,
  onSend,
  onStop,
}: {
  running: boolean;
  cancelling: boolean;
  canStop: boolean;
  sending: boolean;
  disabled: boolean;
  onSend: () => void;
  onStop: () => void;
}) {
  if (running) {
    const label = cancelling
      ? m.sessions_chat_stopping()
      : m.sessions_chat_stop();
    return (
      <Tooltip>
        <TooltipTrigger asChild>
          <InputGroupButton
            size="icon-sm"
            variant="default"
            className="rounded-full"
            disabled={cancelling || !canStop}
            aria-label={label}
            onClick={onStop}
          >
            {cancelling ? <Loader2 className="animate-spin" /> : <Square />}
          </InputGroupButton>
        </TooltipTrigger>
        <TooltipContent>{label}</TooltipContent>
      </Tooltip>
    );
  }
  return (
    <InputGroupButton
      size="icon-sm"
      variant="default"
      className="rounded-full"
      disabled={disabled}
      aria-label={m.sessions_chat_send()}
      onClick={onSend}
    >
      {sending ? <Loader2 className="animate-spin" /> : <ArrowUp />}
    </InputGroupButton>
  );
}

/** Queue edits use the same parts and plugins in an independent editor.
 * They never register as the session draft or as a dictation target. */
export function QueueEditor({
  parts,
  commands,
  disabled,
  onSave,
  onCancel,
  takeFocus,
}: {
  parts: DraftPart[];
  commands: AgentSessionCommandDto[];
  disabled: boolean;
  onSave: (parts: DraftPart[]) => void;
  onCancel: () => void;
  takeFocus: boolean;
}) {
  const editor = usePlateEditor({
    plugins: COMPOSER_PLUGINS,
    value: draftValue(parts),
  });
  const execution = useSessionExecution();
  const [blank, setBlank] = useState(false);
  const intake = useRef<object | null>(null);
  useLayoutEffect(() => {
    intake.current = disabled ? null : {};
    return () => {
      intake.current = null;
    };
  }, [disabled, execution?.lease]);
  const captureIntake = () => {
    const token = intake.current;
    return () => !!token && intake.current === token;
  };
  useEffect(() => {
    editor.setOption(SessionCommandsPlugin, "commands", commands);
  }, [commands, editor]);
  useEffect(() => {
    if (
      takeFocus &&
      (document.activeElement === document.body ||
        document.activeElement?.closest('[role="menu"]'))
    )
      editor.tf.focus({ edge: "endEditor" });
  }, [editor, takeFocus]);
  function save() {
    const next = draftParts(editor.children);
    if (!disabled && !isDraftBlank(next)) onSave(next);
  }
  return (
    <InputGroup className="h-auto flex-col items-stretch">
      <Plate
        editor={editor}
        onChange={({ value }) => setBlank(isDraftBlank(draftParts(value)))}
      >
        <EditorContainer className="max-h-28 min-h-0 overflow-y-auto">
          <Editor
            variant="none"
            className="p-2 text-sm"
            aria-label={m.sessions_queue_edit()}
            readOnly={disabled}
            onPaste={(event) =>
              pasteAttachments(
                editor,
                event,
                captureIntake(),
                execution ? isRemoteCopyKey(execution.projectPath) : undefined,
              )
            }
            onKeyDown={(event) => {
              if (isKeyTaken(event.nativeEvent) || editor.api.isComposing())
                return;
              if (composerKeyAction(event.nativeEvent, false) === "send") {
                event.preventDefault();
                save();
              }
            }}
          />
        </EditorContainer>
      </Plate>
      <InputGroupAddon align="block-end" className="flex-wrap">
        <AttachMenu
          editor={editor}
          disabled={disabled}
          commands={commands.length > 0}
          captureIntake={captureIntake}
        />
        <InputGroupButton
          className="ms-auto"
          disabled={disabled}
          onClick={onCancel}
        >
          {m.sessions_queue_cancel()}
        </InputGroupButton>
        <InputGroupButton
          variant="default"
          disabled={disabled || blank}
          onClick={save}
        >
          {m.sessions_queue_save()}
        </InputGroupButton>
      </InputGroupAddon>
    </InputGroup>
  );
}
