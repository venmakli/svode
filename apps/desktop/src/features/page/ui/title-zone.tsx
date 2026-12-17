import {
  useRef,
  useCallback,
  useEffect,
  useState,
  type KeyboardEvent,
} from "react";
import { SmilePlus, type LucideIcon } from "lucide-react";
import { EmojiPicker } from "@/components/ui/emoji-picker";
import { Field, FieldError } from "@/components/ui/field";
import { cn } from "@/shared/lib/utils";
import * as m from "@/paraglide/messages.js";

interface TitleZoneProps {
  title: string;
  icon: string | null;
  description: string;
  onTitleChange: (title: string) => void;
  onIconChange: (icon: string) => void;
  onDescriptionChange: (description: string) => void;
  onBodyFocus: () => void;
  readOnly?: boolean;
  titleReadOnly?: boolean;
  hideDescription?: boolean;
  fallbackIcon?: LucideIcon;
  fallbackEmoji?: string | null;
  onActivateIdentity?: () => void;
  titleError?: string | null;
  titleErrorId?: string;
  /** A new value focuses the title with its text selected, to rename. */
  titleFocusRequest?: number;
}

export function TitleZone({
  title,
  icon,
  description,
  onTitleChange,
  onIconChange,
  onDescriptionChange,
  onBodyFocus,
  readOnly = false,
  titleReadOnly = readOnly,
  hideDescription = false,
  fallbackIcon: FallbackIcon,
  fallbackEmoji,
  onActivateIdentity,
  titleError,
  titleErrorId = "page-title-error",
  titleFocusRequest = 0,
}: TitleZoneProps) {
  const titleRef = useRef<HTMLInputElement>(null);
  const descriptionRef = useRef<HTMLTextAreaElement>(null);
  const isTitleFocusedRef = useRef(false);
  // A rename from the menu ends on Enter instead of moving to the description.
  const renamingRef = useRef(false);
  const cancelTitleRef = useRef(false);
  const isDescriptionFocusedRef = useRef(false);
  const [isEditingDescription, setIsEditingDescription] = useState(false);
  const canShowDescription = !hideDescription;
  // Treat default "Untitled" as empty so it shows as placeholder
  const defaultTitle = m.editor_untitled();
  const isDefault = title === defaultTitle || title === "Untitled";
  const displayValue = isDefault ? "" : title;
  const [titleDraft, setTitleDraft] = useState(displayValue);
  const [descriptionDraft, setDescriptionDraft] = useState(description);
  const hasDescription = descriptionDraft.trim().length > 0;
  const descriptionExpanded = hasDescription || isEditingDescription;
  const canAddDescription = !readOnly || Boolean(onActivateIdentity);
  const hasIconPresentation = Boolean(
    icon || fallbackEmoji || FallbackIcon || !readOnly,
  );

  useEffect(() => {
    if (!isTitleFocusedRef.current) {
      let cancelled = false;
      queueMicrotask(() => {
        if (!cancelled) setTitleDraft(displayValue);
      });
      return () => {
        cancelled = true;
      };
    }
  }, [displayValue]);

  useEffect(() => {
    if (!isDescriptionFocusedRef.current) {
      let cancelled = false;
      queueMicrotask(() => {
        if (!cancelled) setDescriptionDraft(description);
      });
      return () => {
        cancelled = true;
      };
    }
  }, [description]);

  useEffect(() => {
    if (!titleError) return;
    titleRef.current?.focus();
    const end = titleRef.current?.value.length ?? 0;
    titleRef.current?.setSelectionRange(end, end);
  }, [titleError]);

  const handledFocusRequestRef = useRef(titleFocusRequest);
  useEffect(() => {
    if (titleFocusRequest === handledFocusRequestRef.current) return;
    handledFocusRequestRef.current = titleFocusRequest;
    const node = titleRef.current;
    if (!node || titleReadOnly) return;
    renamingRef.current = true;
    node.focus();
    node.select();
  }, [titleFocusRequest, titleReadOnly]);

  const resizeDescription = useCallback(() => {
    const node = descriptionRef.current;
    if (!node) return;
    node.style.height = "0px";
    node.style.height = `${node.scrollHeight}px`;
  }, []);

  useEffect(() => {
    resizeDescription();
  }, [descriptionDraft, resizeDescription]);

  const focusDescription = useCallback(() => {
    if (readOnly) {
      onActivateIdentity?.();
      return;
    }
    setIsEditingDescription(true);
    requestAnimationFrame(() => {
      const node = descriptionRef.current;
      if (!node || node.tabIndex < 0) return;
      node.focus();
      const end = node.value.length;
      node.setSelectionRange(end, end);
    });
  }, [onActivateIdentity, readOnly]);

  const handleKeyDown = useCallback(
    (e: KeyboardEvent<HTMLInputElement>) => {
      if (e.key === "Escape" && !titleReadOnly) {
        cancelTitleRef.current = true;
        setTitleDraft(displayValue);
        e.currentTarget.blur();
        return;
      }
      if (e.key === "Enter" && renamingRef.current) {
        e.preventDefault();
        e.currentTarget.blur();
        return;
      }
      if (e.key === "Enter") {
        e.preventDefault();
        if (
          !titleReadOnly &&
          !e.repeat &&
          (titleDraft || defaultTitle) === title
        ) {
          onTitleChange(title);
        }
        focusDescription();
      }
    },
    [
      defaultTitle,
      displayValue,
      focusDescription,
      onTitleChange,
      titleReadOnly,
      title,
      titleDraft,
    ],
  );

  const handleDescriptionKeyDown = useCallback(
    (e: KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.key === "Enter") {
        e.preventDefault();
        onBodyFocus();
      }
    },
    [onBodyFocus],
  );

  return (
    <div className="mb-1 flex items-center gap-3">
      {hasIconPresentation ? (
        <div className="flex shrink-0 items-center">
          {icon ? (
            <EmojiPicker
              value={icon}
              onChange={onIconChange}
              size="md"
              disabled={readOnly}
            />
          ) : fallbackEmoji ? (
            <button
              type="button"
              aria-label={title}
              className="flex size-9 items-center justify-center rounded-md text-2xl hover:bg-muted"
              onClick={onActivateIdentity}
              disabled={readOnly && !onActivateIdentity}
            >
              {fallbackEmoji}
            </button>
          ) : FallbackIcon ? (
            <button
              type="button"
              aria-label={title}
              className="flex size-9 items-center justify-center rounded-md text-muted-foreground hover:bg-muted"
              onClick={onActivateIdentity}
              disabled={readOnly && !onActivateIdentity}
            >
              <FallbackIcon />
            </button>
          ) : (
            <EmojiPicker
              value=""
              onChange={onIconChange}
              size="md"
              placeholder={
                <>
                  <span className="sr-only">{m.editor_add_icon()}</span>
                  <SmilePlus
                    aria-hidden
                    className="size-6 text-muted-foreground/40"
                  />
                </>
              }
            />
          )}
        </div>
      ) : null}
      <div className="flex min-w-0 flex-1 flex-col">
        <Field data-invalid={titleError ? "true" : undefined} className="gap-0">
          <input
            ref={titleRef}
            type="text"
            value={titleDraft}
            readOnly={titleReadOnly}
            aria-invalid={titleError ? true : undefined}
            aria-describedby={titleError ? titleErrorId : undefined}
            onFocus={
              titleReadOnly
                ? undefined
                : () => {
                    isTitleFocusedRef.current = true;
                  }
            }
            onBlur={() => {
              isTitleFocusedRef.current = false;
              renamingRef.current = false;
              if (cancelTitleRef.current) {
                cancelTitleRef.current = false;
                return;
              }
              if (titleReadOnly) return;
              const nextTitle = titleDraft || defaultTitle;
              if (nextTitle !== title) onTitleChange(nextTitle);
            }}
            onClick={titleReadOnly ? onActivateIdentity : undefined}
            onChange={(e) => {
              const next = e.target.value;
              setTitleDraft(next);
            }}
            onKeyDown={handleKeyDown}
            data-page-title-input
            data-escape-cancels-edit={titleReadOnly ? undefined : true}
            placeholder={defaultTitle}
            className="min-w-0 bg-transparent text-[22px] font-bold leading-8 outline-none placeholder:text-muted-foreground/40"
          />
          <FieldError id={titleErrorId} className="text-xs leading-4">
            {titleError}
          </FieldError>
        </Field>
        {canShowDescription && (descriptionExpanded || canAddDescription) ? (
          <div className="relative min-h-5">
            {/* Keep the textarea mounted when empty blur restores Add description.
                Removing the blurred control can interrupt WebKit's pointer focus
                transfer to the Page body. */}
            {!readOnly || descriptionExpanded ? (
              <textarea
                ref={descriptionRef}
                value={descriptionDraft}
                rows={1}
                readOnly={readOnly}
                onFocus={() => {
                  isDescriptionFocusedRef.current = true;
                }}
                onChange={(e) => {
                  if (readOnly) return;
                  const next = e.target.value.replace(/\n/g, " ");
                  setDescriptionDraft(next);
                  onDescriptionChange(next);
                  requestAnimationFrame(resizeDescription);
                }}
                onKeyDown={handleDescriptionKeyDown}
                onBlur={() => {
                  isDescriptionFocusedRef.current = false;
                  if (!descriptionDraft.trim()) setIsEditingDescription(false);
                }}
                tabIndex={descriptionExpanded ? undefined : -1}
                aria-hidden={descriptionExpanded ? undefined : true}
                aria-label={m.editor_description_placeholder()}
                placeholder={m.editor_description_placeholder()}
                className={cn(
                  "block min-h-5 w-full resize-none overflow-hidden bg-transparent text-[13px] leading-5 text-muted-foreground outline-none",
                  "placeholder:text-muted-foreground/40",
                  !descriptionExpanded && "pointer-events-none max-h-5 opacity-0",
                )}
              />
            ) : null}
            {!descriptionExpanded && canAddDescription ? (
              <button
                type="button"
                onClick={focusDescription}
                className="absolute start-0 top-0 flex h-5 w-fit items-center rounded-sm px-1 text-[13px] leading-5 text-muted-foreground/60 outline-none transition-colors hover:bg-muted hover:text-muted-foreground focus-visible:ring-2 focus-visible:ring-ring"
              >
                {m.editor_add_description()}
              </button>
            ) : null}
          </div>
        ) : null}
      </div>
    </div>
  );
}
