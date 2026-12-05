import { useEffect, useLayoutEffect } from "react";
import { useContentQuitHeld } from "@/features/artifact";
import { Plate, usePlateEditor } from "platejs/react";

import { Editor, EditorContainer } from "@/components/ui/editor";
import { FixedToolbar } from "@/components/ui/fixed-toolbar";
import { FixedToolbarButtons } from "@/components/ui/fixed-toolbar-buttons";
import { Skeleton } from "@/components/ui/skeleton";
import {
  usePageMergeState,
  type Page,
  type PageMeta,
  type PageSourceConflict,
  type WritePageResult,
} from "@/features/page";
import { cn } from "@/shared/lib/utils";
import { detailPageBodyClassName } from "@/shared/ui/page-layout";

import { usePlateDocumentSession } from "../hooks/use-plate-document-session";
import { EditorMediaAdapterProvider } from "../ui/editor-media-adapter-provider";
import { PageDeletionConflictDialog } from "../ui/page-deletion-conflict-dialog";
import { TocSidebar } from "../ui/toc-sidebar";
import { EditorKit } from "./editor-kit";
import {
  QuitDraftInputPlugin,
  registerQuitGuardedEditor,
} from "./quit-draft-input-plugin";
import * as m from "@/paraglide/messages.js";

const ENABLE_FIXED_FORMATTING_TOOLBAR = false;

interface PlateDocumentEditorProps {
  bodyOnly: true;
  pageScroll?: boolean;
  documentPath?: string | null;
  documentSpaceId?: string | null;
  spacePath?: string | null;
  projectPath?: string | null;
  bodyOnlyMeta?: PageMeta | null;
  initialPage?: Page | null;
  initialPageSpacePath?: string | null;
  onDocumentPathChange?: (path: string) => void;
  prepareManagedImport?: () => Promise<void>;
  documentPathHandoff?: { previousPath: string; path: string } | null;
  readOnly?: boolean;
  registerPersistence?: (
    kind: "body",
    participant: {
      flush: () => Promise<void>;
      discard: () => Promise<void>;
      hasWork: () => boolean;
      drop: () => Promise<void>;
      text: () => string;
      restore: (
        write: (body: string | null) => Promise<WritePageResult>,
      ) => Promise<void>;
    },
  ) => () => void;
  onWriteAccessError?: (
    error: unknown,
    retry: () => Promise<void>,
  ) => Promise<boolean>;
  /** The host already shows that saving is blocked: an explicit save failure stays silent. */
  saveFailureShown?: () => boolean;
  /** True while nothing may be written at the document path; drafts stay unsaved. */
  writesHeld?: () => boolean;
  onSourceConflict?: (conflict: PageSourceConflict | null) => void;
  /** Opens the source conflict recovery after an explicit commit was refused. */
  onCommitRefused?: () => void;
}

export function PlateDocumentEditor({
  bodyOnly,
  pageScroll = false,
  documentPath = null,
  documentSpaceId = null,
  spacePath: spacePathProp = null,
  projectPath: projectPathProp = null,
  bodyOnlyMeta = null,
  initialPage = null,
  initialPageSpacePath = null,
  onDocumentPathChange,
  prepareManagedImport,
  documentPathHandoff = null,
  readOnly = false,
  registerPersistence,
  onWriteAccessError,
  saveFailureShown,
  writesHeld,
  onSourceConflict,
  onCommitRefused,
}: PlateDocumentEditorProps) {
  const editor = usePlateEditor({
    plugins: [...EditorKit, QuitDraftInputPlugin],
  });
  const quitHeld = useContentQuitHeld();
  useLayoutEffect(() => {
    registerQuitGuardedEditor(editor);
  }, [editor]);
  const usePageScroll = bodyOnly && pageScroll;
  const {
    adoptDocumentPath,
    currentDocument,
    currentDocumentSpaceId,
    deserializeToolbarMarkdown,
    documentLoading,
    editorLoadGeneration,
    handleChange,
    projectPath,
    spacePath,
    flushPendingSource,
    discardPendingSource,
    dropPendingSource,
    hasPendingSource,
    pendingSourceText,
    restorePendingSource,
    settlePendingSource,
  } = usePlateDocumentSession({
    bodyOnly,
    bodyOnlyMeta,
    documentPath,
    documentSpaceId,
    editor,
    initialPage,
    initialPageSpacePath,
    onDocumentPathChange,
    documentPathHandoff,
    projectPath: projectPathProp,
    spacePath: spacePathProp,
    readOnly,
    onWriteAccessError,
    saveFailureShown,
    writesHeld,
    onSourceConflict,
    onCommitRefused,
  });

  // Without a choice by properties there is no text to edit: the property
  // panel offers the version of a side for the whole Page (DF-292 R5).
  const merge = usePageMergeState(spacePath, currentDocument);
  const textUnavailable = merge?.merge.type === "unavailable";

  useEffect(() => {
    if (!registerPersistence) return;
    return registerPersistence("body", {
      flush: flushPendingSource,
      discard: discardPendingSource,
      hasWork: hasPendingSource,
      drop: dropPendingSource,
      text: pendingSourceText,
      restore: restorePendingSource,
    });
  }, [
    discardPendingSource,
    dropPendingSource,
    flushPendingSource,
    hasPendingSource,
    pendingSourceText,
    registerPersistence,
    restorePendingSource,
  ]);

  return (
    <EditorMediaAdapterProvider
      documentPath={currentDocument}
      projectPath={projectPath ?? null}
      spaceId={currentDocumentSpaceId}
      spacePath={spacePath || null}
      prepareManagedImport={prepareManagedImport ?? flushPendingSource}
      onDocumentPathChange={adoptDocumentPath}
    >
      <Plate
        editor={editor}
        onChange={handleChange}
        readOnly={readOnly || quitHeld}
      >
        <div
          className={cn(
            "flex w-full flex-col",
            usePageScroll ? "min-h-0" : "h-full",
          )}
        >
          {ENABLE_FIXED_FORMATTING_TOOLBAR ? (
            <FixedToolbar>
              <FixedToolbarButtons
                deserializeMarkdown={deserializeToolbarMarkdown}
              />
            </FixedToolbar>
          ) : null}

          <div
            className={cn(
              "relative",
              usePageScroll ? "overflow-visible" : "flex-1 overflow-hidden",
            )}
          >
            <TocSidebar key={editorLoadGeneration} />
            {documentLoading ? (
              <EditorBodyLoadingState pageScroll={usePageScroll} />
            ) : null}
            <EditorContainer
              className={cn(
                usePageScroll
                  ? "h-auto overflow-visible overflow-y-visible"
                  : "h-full",
                documentLoading && "hidden",
              )}
            >
              {textUnavailable ? null : (
                <Editor
                  variant={usePageScroll ? "none" : "default"}
                  className={cn(usePageScroll && detailPageBodyClassName)}
                  placeholder={m.editor_placeholder_body()}
                />
              )}
            </EditorContainer>
          </div>
        </div>
      </Plate>
      <PageDeletionConflictDialog
        spacePath={spacePath || null}
        path={currentDocument}
        title={bodyOnlyMeta?.title.trim() || currentDocument || ""}
        enabled={!readOnly}
        settlePendingSource={settlePendingSource}
      />
    </EditorMediaAdapterProvider>
  );
}

function EditorBodyLoadingState({ pageScroll }: { pageScroll: boolean }) {
  return (
    <div
      className={cn(
        "mx-auto flex w-full max-w-5xl flex-col gap-3 px-6 py-8",
        !pageScroll && "h-full",
      )}
    >
      <Skeleton className="h-4 w-full" />
      <Skeleton className="h-4 w-11/12" />
      <Skeleton className="h-4 w-4/5" />
      <Skeleton className="mt-4 h-40 w-full" />
    </div>
  );
}
