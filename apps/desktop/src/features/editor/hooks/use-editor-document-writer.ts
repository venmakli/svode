import { useCallback, useEffect, useRef } from "react";
import { MarkdownPlugin } from "@platejs/markdown";
import type { Descendant } from "platejs";
import type { PlateEditor } from "platejs/react";
import { toast } from "sonner";

import {
  composeDecidedPage,
  getPageMergeState,
  isPageFileMissingError,
  pageMergeDecided,
  pageSourceErrorKind,
  setPageMerge,
  setPageMergeWrite,
  UnconfirmedPageBody,
  type Page,
  type PageSourceConflict,
  type WritePageResult,
} from "@/features/page";
import { readPage, writePage } from "@/features/page/page-api";
import {
  commitFileAndMaybeSync,
  commitSaveScopeAndMaybeSync,
  continueGitResolve,
  dirtyPathsForGitSaveScope,
  explicitCommitRefusal,
  gitSaveShortcutLabel,
  gitPathInConflict,
  gitStatusHasDirtyPath,
  getGitSpaceStatus,
  notifyGitSaveFailure,
  refreshGitSpaceStatus,
  resolveGitSaveAllScope,
  selfPathsForGitSaveScope,
  type GitCommitRefusal,
  type GitCommitResult,
  type GitSaveScope,
  type GitSaveScopeLabel,
  type GitSaveScopeTreeNode,
} from "@/features/git/editor";

import { readPageConflicts } from "../api/conflict-marker-api";
import {
  deserializeWithConflicts,
  hasUnresolvedConflicts,
} from "../conflict/parse-conflicts";
import { useEditorStore } from "../model";
import {
  bodyWithSourceLeadingBlankLines,
  withSourceLineEndings,
} from "../model/markdown-io";
import {
  getDocumentBaseline,
  getDocumentCacheKey,
  setCachedDocumentValue,
  setDocumentBaseline,
} from "../model/plate-document-cache";
import { retryWhileSourceBusy } from "../model/source-sync";
import { useEditorSaveResultHandler } from "./use-editor-save-result-handler";
import { useEditorSourceSync } from "./use-editor-source-sync";
import * as m from "@/paraglide/messages.js";

const AUTOSAVE_DEBOUNCE_MS = 1000;
/** Body-preserving source changes adopted before a stale write becomes a conflict. */
const STALE_REBASE_ATTEMPTS = 2;

interface MutableRef<T> {
  current: T;
}

/**
 * Who presents a commit refused after the save wrote the Page: the save
 * shortcut of the surface in a notification, or the caller it is thrown to
 * ("Changes"). Either way the written Page counts as saved.
 */
export type CommitFailurePresentation = "notify" | "throw";

/** A commit that failed after the write went through. */
interface CommitFailure {
  error: unknown;
}

interface UseEditorDocumentWriterInput {
  activeWsId: string | null;
  bufferTimerRef: MutableRef<ReturnType<typeof setTimeout> | null>;
  cancelDebounce: () => void;
  clearUnsaved: (scopePath: string | null | undefined, path: string) => void;
  currentCacheKeyRef: MutableRef<string | null>;
  currentDocument: string | null;
  currentPathRef: MutableRef<string | null>;
  debounceTimerRef: MutableRef<ReturnType<typeof setTimeout> | null>;
  descriptionRef: MutableRef<string>;
  editor: PlateEditor | null;
  iconRef: MutableRef<string | null>;
  isDebouncePendingRef: MutableRef<boolean>;
  isLoadingRef: MutableRef<boolean>;
  loadEditorValue: (value: Descendant[]) => Descendant[];
  onSourcePageLoaded: (page: Page) => void;
  onSourceMetadata: (page: Page) => void;
  onSourceConflict?: (conflict: PageSourceConflict | null) => void;
  ownNoncesRef: MutableRef<Set<string>>;
  patchPageTreeMeta: (
    spaceId: string,
    path: string,
    title: string,
    icon: string | null,
    description: string | null,
  ) => void;
  projectPath: string | null;
  saveScopeTree: readonly GitSaveScopeTreeNode[];
  spacePath: string;
  titleRef: MutableRef<string>;
  readOnly: boolean;
  onWriteAccessError?: (
    error: unknown,
    retry: () => Promise<void>,
  ) => Promise<boolean>;
  /** The host already shows that saving is blocked. */
  saveFailureShown?: () => boolean;
  /**
   * True while nothing may be written at the path, such as a Page whose file
   * disappeared outside this window: the draft stays unsaved.
   */
  writesHeld?: () => boolean;
}

/** Writes the source of a gone Page with `body` as its text. */
export type EditorSourceRestoreWrite = (
  body: string | null,
) => Promise<WritePageResult>;

interface UseEditorDocumentWriterResult {
  /**
   * An explicit commit of the Page; a refusal is returned before any write.
   * A failed write blocks saving and throws; a failed commit is presented as
   * `commitFailure` says (thrown by default).
   */
  handleSave: (
    commitFailure?: CommitFailurePresentation,
  ) => Promise<GitCommitRefusal | null>;
  handleSaveAll: (
    scope?: GitSaveScope,
    commitFailure?: CommitFailurePresentation,
  ) => Promise<GitCommitRefusal | null>;
  /** True while a draft waits for the user's choice in a source conflict. */
  hasSourceConflict: () => boolean;
  scheduleAutoSave: () => void;
  flushPendingSource: () => Promise<void>;
  /**
   * Writes the draft and waits for the merge resolution of what it wrote;
   * false when the draft stays unsaved.
   */
  settlePendingSource: () => Promise<boolean>;
  /** Drops the unsaved body and loads the saved source, writing nothing. */
  discardPendingSource: () => Promise<void>;
  /** Drops the unsaved body without reading the source, whose file is gone. */
  dropPendingSource: () => Promise<void>;
  /** Whether a body draft is unsaved, pending, in flight or held. */
  hasPendingSource: () => boolean;
  /** The body text with its unsaved edits, as a write would send it. */
  pendingSourceText: () => string;
  /** Writes the gone source again through `write` and adopts it as saved. */
  restorePendingSource: (write: EditorSourceRestoreWrite) => Promise<void>;
  /** Brings the editor in line with a source another writer changed. */
  reconcileExternalChange: (path: string) => Promise<void>;
}

export function useEditorDocumentWriter({
  activeWsId,
  bufferTimerRef,
  cancelDebounce,
  clearUnsaved,
  currentCacheKeyRef,
  currentDocument,
  currentPathRef,
  debounceTimerRef,
  descriptionRef,
  editor,
  iconRef,
  isDebouncePendingRef,
  isLoadingRef,
  loadEditorValue,
  onSourcePageLoaded,
  onSourceMetadata,
  onSourceConflict,
  ownNoncesRef,
  patchPageTreeMeta,
  projectPath,
  saveScopeTree,
  spacePath,
  titleRef,
  readOnly,
  onWriteAccessError,
  saveFailureShown,
  writesHeld,
}: UseEditorDocumentWriterInput): UseEditorDocumentWriterResult {
  const sourceWriteChainRef = useRef<Promise<void>>(Promise.resolve());
  const scheduleActiveAutoSaveRef = useRef<(() => void) | null>(null);
  const unconfirmedBodyRef = useRef<UnconfirmedPageBody | null>(null);
  const pendingAutoSaveRef = useRef<Promise<void> | null>(null);
  const resolutionChainRef = useRef<Promise<void>>(Promise.resolve());
  const autoSavePausedRef = useRef(false);
  const {
    applyAutoSaveResult,
    applySavedDocumentResult,
    clearCommittedMarkers,
  } = useEditorSaveResultHandler({
    activeWsId,
    clearUnsaved,
    descriptionRef,
    editor,
    iconRef,
    patchPageTreeMeta,
    spacePath,
    titleRef,
  });

  const baselineKey = useCallback(
    (path: string) => getDocumentCacheKey(spacePath, path),
    [spacePath],
  );

  /**
   * The editor text as the body of `path` is written: it keeps the leading
   * blank lines and the line ending style of the source it was edited from
   * (DF-201, DF-250), the baseline unless `base` is given.
   */
  const bodyOf = useCallback(
    (path: string, base?: string) => {
      if (!editor) return "";
      const markdown = editor.getApi(MarkdownPlugin).markdown.serialize();
      const sourceBody =
        base ?? getDocumentBaseline(baselineKey(path))?.body ?? "";
      return withSourceLineEndings(
        sourceBody,
        bodyWithSourceLeadingBlankLines(sourceBody, markdown),
      );
    },
    [baselineKey, editor],
  );

  /**
   * Writes the editor text as the body of `path` edited from `sourceVersion`.
   * A body write never renames the Page; its title changes as a Page field.
   */
  const writeSource = useCallback(
    async (
      explicitSave: boolean,
      path: string,
      sourceVersion: string,
    ): Promise<WritePageResult | null> => {
      const write = async () => {
        if (!editor || !spacePath) return null;
        if (unconfirmedBodyRef.current?.path === path)
          throw unconfirmedBodyRef.current;

        // A Page with its frontmatter in conflict is written once every
        // disputed property and text block is decided, in one write of the
        // properties the decisions give and the text (DF-292 R4).
        const merge = getPageMergeState(spacePath, path);
        if (merge && !pageMergeDecided(merge)) {
          if (explicitSave) {
            toast.error(m.page_merge_save_blocked());
          }
          return null;
        }

        if (hasUnresolvedConflicts(editor.children)) {
          if (explicitSave) {
            toast.error(m.page_conflict_save_blocked());
          }
          return null;
        }

        const body = bodyOf(
          path,
          merge?.merge.type === "merged" ? merge.merge.body : undefined,
        );
        let content = body;
        if (merge) {
          setPageMergeWrite(spacePath, path, { status: "writing" });
          try {
            const composed = await composeDecidedPage(
              spacePath,
              path,
              merge,
              body,
            );
            if (composed.type === "unresolved") {
              setPageMergeWrite(spacePath, path, {
                status: "refused",
                finding: composed.finding,
              });
              return null;
            }
            content = composed.content;
          } catch (error) {
            setPageMergeWrite(spacePath, path, {
              status: "failed",
              message: String(error),
            });
            return null;
          }
        }
        const cacheKey = currentCacheKeyRef.current;
        let result: WritePageResult;
        try {
          result = await retryWhileSourceBusy(() =>
            writePage({
              spacePath,
              path,
              content,
              projectPath: projectPath ?? null,
              sourceVersion,
            }),
          );
        } catch (error) {
          if (merge) setPageMergeWrite(spacePath, path, { status: "idle" });
          if (pageSourceErrorKind(error) === "operation_outcome_unknown") {
            const unknown = new UnconfirmedPageBody(
              path,
              async () => {
                if (
                  !scheduleActiveAutoSaveRef.current ||
                  unconfirmedBodyRef.current !== unknown
                )
                  return false;
                const page = await readPage({ spacePath, path }).catch(
                  () => null,
                );
                if (
                  unconfirmedBodyRef.current !== unknown ||
                  currentCacheKeyRef.current !== cacheKey ||
                  !page?.source_version ||
                  page.source_version === sourceVersion ||
                  page.body !== content
                )
                  return false;
                setDocumentBaseline(baselineKey(path), {
                  version: page.source_version,
                  body,
                });
                unconfirmedBodyRef.current = null;
                autoSavePausedRef.current = false;
                if (merge) setPageMerge(spacePath, path, null);
                if (bodyOf(path) === body) {
                  clearUnsaved(spacePath, path);
                  setCachedDocumentValue(spacePath, path, editor.children);
                } else {
                  // The check only read the source. A later edit still owns a save.
                  scheduleActiveAutoSaveRef.current?.();
                }
                return true;
              },
              error,
            );
            unconfirmedBodyRef.current = unknown;
            autoSavePausedRef.current = true;
            throw unknown;
          }
          throw error;
        }

        if (result.writeNonce) {
          ownNoncesRef.current.add(result.writeNonce);
        }
        if (result.sourceVersion) {
          setDocumentBaseline(baselineKey(path), {
            version: result.sourceVersion,
            body,
          });
        }
        // The Page reads again: its properties leave the conflict mode.
        if (merge) setPageMerge(spacePath, path, null);

        return result;
      };
      const result = sourceWriteChainRef.current.then(write, write);
      sourceWriteChainRef.current = result.then(
        () => undefined,
        () => undefined,
      );
      return result;
    },
    [
      baselineKey,
      bodyOf,
      clearUnsaved,
      currentCacheKeyRef,
      editor,
      ownNoncesRef,
      projectPath,
      spacePath,
    ],
  );

  /**
   * After a write of `path`: while Git holds it unresolved, in a merge or
   * without an operation, the write resolves it, an autosave as much as ⌘S;
   * `always` continues the merge for any Page, as ⌘S in a merge does. The
   * backend refuses a file with marker lines left (1.F п. 3). A conflict a
   * write does not decide, such as modify/delete, stays unresolved, and an
   * `explicitSave` names where its choice is made (DF-354 R1, R4). One
   * resolution at a time, outside the write chain; a refusal is named,
   * never thrown.
   */
  const resolveWrittenPage = useCallback(
    (
      path: string,
      {
        always = false,
        explicitSave = false,
      }: { always?: boolean; explicitSave?: boolean } = {},
    ): Promise<void> => {
      const resolve = async () => {
        if (!always && !gitPathInConflict(spacePath, path)) return;
        await continueGitResolve(spacePath, path, titleRef.current || path, {
          explicitSave,
        });
      };
      const run = resolutionChainRef.current.then(resolve);
      resolutionChainRef.current = run;
      return run;
    },
    [spacePath, titleRef],
  );

  const setAutoSavePaused = useCallback(
    (paused: boolean) => {
      autoSavePausedRef.current = paused;
      if (paused) cancelDebounce();
    },
    [cancelDebounce],
  );

  const loadSource = useCallback(
    async (path: string, page: Page) => {
      if (!editor) return;
      const { markerSize, merge, text, bases } = await readPageConflicts(
        spacePath,
        path,
        page,
      );
      isLoadingRef.current = true;
      try {
        setPageMerge(spacePath, path, merge);
        const loadedValue = loadEditorValue(
          deserializeWithConflicts(editor, text, markerSize, bases),
        );
        setCachedDocumentValue(spacePath, path, loadedValue);
        if (page.source_version) {
          setDocumentBaseline(baselineKey(path), {
            version: page.source_version,
            body: page.body,
          });
        }
        clearUnsaved(spacePath, path);
        onSourcePageLoaded(page);
      } finally {
        isLoadingRef.current = false;
      }
    },
    [
      baselineKey,
      clearUnsaved,
      editor,
      isLoadingRef,
      loadEditorValue,
      onSourcePageLoaded,
      spacePath,
    ],
  );

  const sourceSync = useEditorSourceSync({
    baseline: (path) => getDocumentBaseline(baselineKey(path)),
    setBaseline: (path, baseline) =>
      setDocumentBaseline(baselineKey(path), baseline),
    hasDraft: (path) =>
      debounceTimerRef.current !== null ||
      useEditorStore.getState().hasUnsaved(spacePath, path),
    whenWritesSettled: () => sourceWriteChainRef.current,
    readSource: (path) => readPage({ spacePath, path }),
    loadSource,
    adoptMetadata: onSourceMetadata,
    writeDraft: async (path, sourceVersion) => {
      const cacheKey = currentCacheKeyRef.current;
      const result = await writeSource(false, path, sourceVersion);
      applyAutoSaveResult(result, path, cacheKey);
      if (result) {
        void refreshGitSpaceStatus(spacePath);
        void resolveWrittenPage(path);
      }
      return result;
    },
    setAutoSavePaused,
    report: (conflict) => onSourceConflict?.(conflict),
    onResolved: (choice) => {
      if (choice === "loaded") toast.info(m.page_source_conflict_loaded());
      // Back from the recovery actions at the kept caret; a plain DOM focus
      // of the editable would put it at the start of the document.
      editor?.tf.focus();
    },
  });

  const performWrite = useCallback(
    async (
      explicitSave: boolean,
      targetPath?: string,
    ): Promise<WritePageResult | null> => {
      const path = targetPath ?? currentPathRef.current;
      if (!editor || !path || !spacePath || writesHeld?.()) return null;
      for (let attempt = 0; ; attempt += 1) {
        if (sourceSync.isOpen()) return null;
        const baseline = getDocumentBaseline(baselineKey(path));
        if (baseline) {
          try {
            return await writeSource(explicitSave, path, baseline.version);
          } catch (error) {
            if (pageSourceErrorKind(error) !== "source_stale") throw error;
          }
        }
        const outcome = await sourceSync.reconcile(path, "stale", {
          rebase: attempt < STALE_REBASE_ATTEMPTS,
        });
        if (outcome !== "rebased") return null;
      }
    },
    [
      baselineKey,
      currentPathRef,
      editor,
      sourceSync,
      spacePath,
      writeSource,
      writesHeld,
    ],
  );

  const reconcileExternalChange = useCallback(
    async (path: string) => {
      try {
        // While the file is gone only its return is news: a failed read of
        // the gone file is no conflict of the draft.
        await sourceWriteChainRef.current;
        if (unconfirmedBodyRef.current?.path === path) return;
        if (writesHeld?.()) await readPage({ spacePath, path });
        await sourceSync.reconcile(path, "external");
      } catch (error) {
        // A file gone is told by the Page that shows it, not as a failure.
        if (writesHeld?.() || isPageFileMissingError(error, path)) return;
        console.error("Failed to reload document:", error);
      }
    },
    [sourceSync, spacePath, writesHeld],
  );

  // Any write of the source that went through ends a pause of autosave, also
  // a retried explicit save; one that opened a source conflict keeps it.
  const resumeAutoSave = useCallback(() => {
    if (!sourceSync.isOpen()) autoSavePausedRef.current = false;
  }, [sourceSync]);

  const persistLatestSource = useCallback(async () => {
    const path = currentPathRef.current;
    const cacheKey = currentCacheKeyRef.current;
    const write = async () => {
      const value = editor?.children;
      const result = await performWrite(false);
      if (result && path && path === currentPathRef.current) {
        // An acknowledgement covers the submitted body. Edits made while it
        // was in flight keep their dirty marker and their scheduled save.
        if (
          editor?.children === value ||
          bodyOf(path) === getDocumentBaseline(baselineKey(path))?.body
        ) {
          applyAutoSaveResult(result, path, cacheKey);
          if (debounceTimerRef.current) cancelDebounce();
        }
      }
      if (result) {
        void refreshGitSpaceStatus(spacePath);
        if (path) void resolveWrittenPage(path);
      }
    };
    try {
      await write();
      resumeAutoSave();
    } catch (error) {
      if (
        onWriteAccessError &&
        (await onWriteAccessError(error, async () => {
          await write();
          resumeAutoSave();
        }))
      ) {
        autoSavePausedRef.current = true;
        return;
      }
      throw error;
    }
  }, [
    applyAutoSaveResult,
    baselineKey,
    bodyOf,
    cancelDebounce,
    currentCacheKeyRef,
    currentPathRef,
    debounceTimerRef,
    editor,
    onWriteAccessError,
    performWrite,
    resolveWrittenPage,
    resumeAutoSave,
    spacePath,
  ]);

  useEffect(() => {
    if (!readOnly && !sourceSync.isOpen() && !saveFailureShown?.())
      autoSavePausedRef.current = false;
  }, [readOnly, saveFailureShown, sourceSync]);

  // A reconnect flush can meet an autosave awaiting its recovered result.
  // Decide whether work remains after that save applied its result or paused.
  const savePendingSource = useCallback(
    (debounced: boolean) => {
      const previous = pendingAutoSaveRef.current;
      const cacheKey = currentCacheKeyRef.current;
      const save = async () => {
        await sourceWriteChainRef.current;
        const path = currentPathRef.current;
        if (
          !path ||
          !scheduleActiveAutoSaveRef.current ||
          currentCacheKeyRef.current !== cacheKey ||
          autoSavePausedRef.current
        )
          return;
        if (
          (!previous && debounced) ||
          useEditorStore.getState().hasUnsaved(spacePath, path)
        ) {
          await persistLatestSource();
        }
      };
      const pending = previous ? previous.then(save) : save();
      pendingAutoSaveRef.current = pending;
      return pending.finally(() => {
        if (pendingAutoSaveRef.current === pending)
          pendingAutoSaveRef.current = null;
      });
    },
    [currentCacheKeyRef, currentPathRef, persistLatestSource, spacePath],
  );

  const scheduleAutoSave = useCallback(() => {
    if (
      readOnly ||
      autoSavePausedRef.current ||
      !currentPathRef.current ||
      !spacePath
    ) {
      return;
    }
    if (debounceTimerRef.current) {
      clearTimeout(debounceTimerRef.current);
    }
    if (bufferTimerRef.current) {
      clearTimeout(bufferTimerRef.current);
      bufferTimerRef.current = null;
    }
    const cacheKey = currentCacheKeyRef.current;
    isDebouncePendingRef.current = true;
    debounceTimerRef.current = setTimeout(() => {
      debounceTimerRef.current = null;
      if (
        !scheduleActiveAutoSaveRef.current ||
        currentCacheKeyRef.current !== cacheKey
      )
        return;
      void savePendingSource(true)
        .catch((err) => {
          console.error("Auto-save failed:", err);
        })
        .finally(() => {
          if (
            !scheduleActiveAutoSaveRef.current ||
            currentCacheKeyRef.current !== cacheKey
          )
            return;
          bufferTimerRef.current = setTimeout(() => {
            bufferTimerRef.current = null;
            isDebouncePendingRef.current = false;
          }, 500);
        });
    }, AUTOSAVE_DEBOUNCE_MS);
  }, [
    bufferTimerRef,
    currentCacheKeyRef,
    currentPathRef,
    debounceTimerRef,
    isDebouncePendingRef,
    savePendingSource,
    readOnly,
    spacePath,
  ]);

  useEffect(() => {
    scheduleActiveAutoSaveRef.current = scheduleAutoSave;
    return () => {
      scheduleActiveAutoSaveRef.current = null;
    };
  }, [scheduleAutoSave]);

  useEffect(
    () => () => {
      unconfirmedBodyRef.current = null;
    },
    [spacePath, currentDocument],
  );

  const flushPendingSource = useCallback(async () => {
    const hasPendingDebounce = Boolean(debounceTimerRef.current);
    cancelDebounce();
    await savePendingSource(hasPendingDebounce);
  }, [cancelDebounce, debounceTimerRef, savePendingSource]);

  const discardPendingSource = useCallback(async () => {
    cancelDebounce();
    await sourceWriteChainRef.current;
    const path = currentPathRef.current;
    if (path && editor && spacePath) {
      let page: Page | null = null;
      try {
        page = await readPage({ spacePath, path });
      } catch (error) {
        // A file gone meanwhile has no saved source to show: the draft is
        // dropped and leaving goes on.
        if (!isPageFileMissingError(error, path)) throw error;
      }
      if (page) await loadSource(path, page);
      else clearUnsaved(spacePath, path);
    }
    // Closes an open source conflict: its draft is what is discarded.
    sourceSync.dispose();
    unconfirmedBodyRef.current = null;
    autoSavePausedRef.current = false;
  }, [
    cancelDebounce,
    clearUnsaved,
    currentPathRef,
    editor,
    loadSource,
    sourceSync,
    spacePath,
  ]);

  const dropPendingSource = useCallback(async () => {
    cancelDebounce();
    await sourceWriteChainRef.current;
    const path = currentPathRef.current;
    if (path && spacePath) clearUnsaved(spacePath, path);
    unconfirmedBodyRef.current = null;
    sourceSync.dispose();
    autoSavePausedRef.current = false;
  }, [cancelDebounce, clearUnsaved, currentPathRef, sourceSync, spacePath]);

  const hasPendingSource = useCallback(() => {
    const path = currentPathRef.current;
    return (
      debounceTimerRef.current !== null ||
      sourceSync.isOpen() ||
      Boolean(path && useEditorStore.getState().hasUnsaved(spacePath, path))
    );
  }, [currentPathRef, debounceTimerRef, sourceSync, spacePath]);

  /**
   * Writes the pending draft and waits for the merge resolution of what it
   * wrote, before an explicit choice for the conflict of the path; false
   * when the draft stays unsaved (DF-354 R3).
   */
  const settlePendingSource = useCallback(async () => {
    await flushPendingSource();
    await resolutionChainRef.current;
    return !hasPendingSource();
  }, [flushPendingSource, hasPendingSource]);

  const pendingSourceText = useCallback(() => {
    const path = currentPathRef.current;
    return path ? bodyOf(path) : "";
  }, [bodyOf, currentPathRef]);

  const restorePendingSource = useCallback(
    async (write: EditorSourceRestoreWrite) => {
      cancelDebounce();
      const restore = async () => {
        const path = currentPathRef.current;
        const cacheKey = currentCacheKeyRef.current;
        if (!editor || !path || !spacePath) {
          await write(null);
          return;
        }
        const body = bodyOf(path);
        const result = await write(body);
        if (result.writeNonce) ownNoncesRef.current.add(result.writeNonce);
        if (result.sourceVersion)
          setDocumentBaseline(baselineKey(path), {
            version: result.sourceVersion,
            body,
          });
        autoSavePausedRef.current = false;
        // Text typed while the file was written stays a draft for autosave.
        if (bodyOf(path) === body) applyAutoSaveResult(result, path, cacheKey);
        else if (!debounceTimerRef.current) scheduleAutoSave();
      };
      const result = sourceWriteChainRef.current.then(restore, restore);
      sourceWriteChainRef.current = result.then(
        () => undefined,
        () => undefined,
      );
      await result;
    },
    [
      applyAutoSaveResult,
      baselineKey,
      bodyOf,
      cancelDebounce,
      currentCacheKeyRef,
      currentPathRef,
      debounceTimerRef,
      editor,
      ownNoncesRef,
      scheduleAutoSave,
      spacePath,
    ],
  );

  /** The commit after a write: its failure is returned, not thrown. */
  const commitWritten = useCallback(
    async (
      commit: () => Promise<GitCommitResult | null>,
    ): Promise<CommitFailure | null> => {
      let committed: GitCommitResult | null;
      try {
        committed = await commit();
      } catch (error) {
        return { error };
      }
      clearCommittedMarkers(committed);
      return null;
    },
    [clearCommittedMarkers],
  );

  /** Writes the Page, then commits it; only a failed write throws. */
  const saveCurrentSurface =
    useCallback(async (): Promise<CommitFailure | null> => {
      if (!currentDocument) return null;
      const result = await performWrite(true);
      if (!result) return null;
      resumeAutoSave();

      applySavedDocumentResult(currentDocument);
      const status = getGitSpaceStatus(spacePath);
      if (status?.hasConflicts) {
        await resolveWrittenPage(currentDocument, {
          always: true,
          explicitSave: true,
        });
        return null;
      }
      return commitWritten(() =>
        commitFileAndMaybeSync(
          spacePath,
          currentDocument,
          projectPath ?? undefined,
        ),
      );
    }, [
      applySavedDocumentResult,
      commitWritten,
      currentDocument,
      performWrite,
      projectPath,
      resolveWrittenPage,
      resumeAutoSave,
      spacePath,
    ]);

  const handleSave = useCallback(
    async (commitFailure: CommitFailurePresentation = "throw") => {
      if (!editor || !currentDocument || !spacePath) return null;

      const status = getGitSpaceStatus(spacePath);
      const currentSurfaceDirty =
        useEditorStore.getState().hasUnsaved(spacePath, currentDocument) ||
        gitStatusHasDirtyPath(status, currentDocument);
      if (!currentSurfaceDirty) {
        showCurrentSurfaceCleanFeedback(
          status,
          resolveGitSaveAllScope({
            activePath: currentDocument,
            tree: saveScopeTree,
          }),
          currentDocument,
        );
        return null;
      }
      const refusal = explicitCommitRefusal(spacePath, {
        kind: "file",
        path: currentDocument,
        label: "page",
      });
      if (refusal) return refusal;

      cancelDebounce();
      let failure: CommitFailure | null;
      try {
        failure = await saveCurrentSurface();
      } catch (error) {
        if (
          onWriteAccessError &&
          (await onWriteAccessError(error, async () =>
            notifyCommitFailure(await saveCurrentSurface()),
          ))
        ) {
          throw error;
        }
        console.error("Failed to save document:", error);
        if (!saveFailureShown?.()) toast.error(m.editor_error_save());
        throw error;
      }
      presentCommitFailure(failure, commitFailure);
      return null;
    },
    [
      cancelDebounce,
      currentDocument,
      editor,
      onWriteAccessError,
      saveCurrentSurface,
      saveFailureShown,
      saveScopeTree,
      spacePath,
    ],
  );

  const handleSaveAll = useCallback(
    async (
      explicitScope?: GitSaveScope,
      commitFailure: CommitFailurePresentation = "throw",
    ) => {
      if (!spacePath) return null;
      const saveAllScope =
        explicitScope ??
        resolveGitSaveAllScope({
          activePath: currentDocument,
          tree: saveScopeTree,
        });
      const refusal = explicitCommitRefusal(spacePath, saveAllScope);
      if (refusal) return refusal;
      cancelDebounce();

      const commitScope = (extraPaths: string[]) => () =>
        commitSaveScopeAndMaybeSync(
          spacePath,
          saveAllScope,
          extraPaths,
          projectPath ?? undefined,
        );

      if (
        !editor ||
        !currentDocument ||
        !useEditorStore.getState().hasUnsaved(spacePath, currentDocument)
      ) {
        presentCommitFailure(
          await commitWritten(commitScope([])),
          commitFailure,
        );
        return null;
      }

      const saveAll = async (): Promise<CommitFailure | null> => {
        const result = await performWrite(true);
        if (!result) return null;
        resumeAutoSave();
        applySavedDocumentResult(currentDocument, {
          cacheCurrentDocument: false,
        });
        await resolveWrittenPage(currentDocument, { explicitSave: true });
        return commitWritten(commitScope([currentDocument]));
      };
      let failure: CommitFailure | null;
      try {
        failure = await saveAll();
      } catch (err) {
        if (
          onWriteAccessError &&
          (await onWriteAccessError(err, async () =>
            notifyCommitFailure(await saveAll()),
          ))
        ) {
          throw err;
        }
        console.error("Save-all failed:", err);
        toast.error(m.editor_error_save());
        throw err;
      }
      presentCommitFailure(failure, commitFailure);
      return null;
    },
    [
      applySavedDocumentResult,
      cancelDebounce,
      commitWritten,
      currentDocument,
      editor,
      onWriteAccessError,
      performWrite,
      projectPath,
      resolveWrittenPage,
      resumeAutoSave,
      saveScopeTree,
      spacePath,
    ],
  );

  return {
    discardPendingSource,
    dropPendingSource,
    flushPendingSource,
    handleSave,
    handleSaveAll,
    hasPendingSource,
    hasSourceConflict: sourceSync.isOpen,
    pendingSourceText,
    reconcileExternalChange,
    restorePendingSource,
    scheduleAutoSave,
    settlePendingSource,
  };
}

/** A retry the Page runs after a failed write has no caller to throw to. */
function notifyCommitFailure(failure: CommitFailure | null) {
  if (failure) notifyGitSaveFailure(failure.error);
}

function presentCommitFailure(
  failure: CommitFailure | null,
  presentation: CommitFailurePresentation,
) {
  if (!failure) return;
  if (presentation === "throw") throw failure.error;
  notifyGitSaveFailure(failure.error);
}

function showCurrentSurfaceCleanFeedback(
  status: ReturnType<typeof getGitSpaceStatus>,
  saveAllScope: GitSaveScope,
  currentDocument: string,
) {
  const selfPaths = new Set([
    ...selfPathsForGitSaveScope(saveAllScope),
    currentDocument,
  ]);
  const descendantDirtyCount = dirtyPathsForGitSaveScope(
    status,
    saveAllScope,
  ).filter((path) => !selfPaths.has(path)).length;

  if (descendantDirtyCount > 0) {
    toast.info(
      m.git_save_current_clean_scope({
        count: String(descendantDirtyCount),
        scope: gitSaveScopeLabel(saveAllScope.label),
        shortcut: gitSaveShortcutLabel("descendants"),
      }),
    );
    return;
  }

  toast.info(m.git_save_current_clean());
}

function gitSaveScopeLabel(label: GitSaveScopeLabel): string {
  switch (label) {
    case "collection":
      return m.git_save_scope_collection();
    case "folder":
      return m.git_save_scope_folder();
    case "page":
      return m.git_save_scope_page();
    case "space":
      return m.git_save_scope_space();
  }
}
