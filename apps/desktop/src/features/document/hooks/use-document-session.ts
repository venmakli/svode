import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { ExternalOpenBinding } from "@/features/external-open";
import { SingleFlightRefreshCoordinator } from "@/shared/lib/single-flight-refresh-coordinator";

import {
  checkDocumentSource,
  documentExternalOpenTarget,
  loadDocumentBytes,
  loadDocumentDescriptor,
  releaseDocumentSource,
  subscribeDocumentInvalidated,
} from "../api/document-api";
import {
  DocumentRuntimeSession,
  documentSessionCoordinator,
} from "../model/session";
import {
  createDocumentViewState,
  DEFAULT_DOCUMENT_VIEW_STATE,
  documentFormatFromPath,
  documentHasInlinePreview,
  documentTargetKey,
  type DocumentFailure,
  type DocumentSessionState,
  type DocumentSourceDescriptor,
  type DocumentTarget,
  type DocumentViewState,
} from "../model/types";
import {
  DocxPasswordFailure,
  DocxRuntimeFailure,
  isDocxAbortError,
  openDocxDocument,
} from "../docx/docx-runtime";
import { extractDocxText } from "../docx/docx-text-index";
import {
  isXlsxAbortError,
  openXlsxWorkbook,
  XlsxPasswordFailure,
  XlsxRuntimeFailure,
} from "../xlsx/xlsx-runtime";
import { extractXlsxText } from "../xlsx/xlsx-text-index";
import {
  isPptxAbortError,
  openPptxPresentation,
  PptxPasswordFailure,
  PptxRuntimeFailure,
} from "../pptx/pptx-runtime";
import { extractPptxText } from "../pptx/pptx-text-index";
import {
  isAbortError,
  openPdfDocument,
  PdfRuntimeFailure,
} from "../pdf/pdf-runtime";
import { extractPdfText } from "../pdf/pdf-text-index";

let nextSessionId = 1;

/** The surface keeps the target the same object while it names one file. */
export function useDocumentSession(stableTarget: DocumentTarget) {
  const [retryKey, setRetryKey] = useState(0);
  const [state, setState] = useState<DocumentSessionState>({
    phase: "loading",
    progress: 0,
  });
  const [source, setSource] = useState<DocumentSourceDescriptor | null>(null);
  const [viewState, setViewState] = useState<DocumentViewState>({
    ...DEFAULT_DOCUMENT_VIEW_STATE,
  });
  const [externalOpenError, setExternalOpenError] = useState<string | null>(
    null,
  );
  const sessionRef = useRef<DocumentRuntimeSession | null>(null);
  const targetKey = documentTargetKey(stableTarget);

  useEffect(() => {
    const session = new DocumentRuntimeSession(
      nextSessionId++,
      targetKey,
      createDocumentViewState(documentFormatFromPath(stableTarget.path)),
    );
    sessionRef.current = session;
    setExternalOpenError(null);
    setSource(null);
    setState({ phase: "loading", progress: 0.05 });

    void (async () => {
      if (!(await documentSessionCoordinator.activate(session))) return;
      setViewState(session.getViewState());
      try {
        const descriptor = await loadDocumentDescriptor(stableTarget);
        if (session.signal.aborted) {
          await releaseDocumentSource(descriptor);
          return;
        }
        session.addDisposer(() => releaseDocumentSource(descriptor));
        // An invalidation is only a hint: the file changed when its
        // generation did. Events during a check are checked after it.
        const sourceCheck = new SingleFlightRefreshCoordinator<void>({
          debounceMs: 0,
          load: () => checkDocumentSource(stableTarget, descriptor),
          onFailure: (error) => {
            if (sessionRef.current !== session || session.signal.aborted) {
              return;
            }
            sessionRef.current = null;
            void documentSessionCoordinator.release(session);
            setState({ failure: failureFromError(error), phase: "failed" });
          },
          onSuccess: () => undefined,
        });
        session.addDisposer(() => sourceCheck.dispose());
        session.setSourceCheck(() => void sourceCheck.invalidate());
        setSource(descriptor);
        if (!documentHasInlinePreview(descriptor.format)) {
          setState({
            failure: { kind: "external_only" },
            phase: "failed",
          });
          return;
        }
        setState({ phase: "loading", progress: 0.25 });
        const bytes = await loadDocumentBytes(
          stableTarget,
          descriptor,
          session.signal,
        );
        if (session.signal.aborted) return;
        setState({ phase: "loading", progress: 0.35 });
        if (descriptor.format === "pptx") {
          const loadPptx = async (password?: string) => {
            if (session.signal.aborted) return;
            setState({ phase: "loading", progress: 0.35 });
            try {
              const presentation = await openPptxPresentation({
                bytes,
                onLoading: (progress) => {
                  if (!session.signal.aborted) {
                    setState({ phase: "loading", progress });
                  }
                },
                password,
                session,
              });
              if (session.signal.aborted) return;
              session.setPasswordHandler(null);
              setState({
                format: "pptx",
                phase: "ready",
                presentation,
                textIndex: {
                  complete: false,
                  slides: [],
                  truncated: false,
                },
              });
              void extractPptxText(presentation, session.signal)
                .then((textIndex) => {
                  if (session.signal.aborted) return;
                  setState((current) =>
                    current.phase === "ready" &&
                    current.format === "pptx" &&
                    current.presentation === presentation
                      ? { ...current, textIndex }
                      : current,
                  );
                })
                .catch(() => undefined);
            } catch (error) {
              if (session.signal.aborted || isPptxAbortError(error)) return;
              if (error instanceof PptxPasswordFailure) {
                setState({
                  format: "pptx",
                  incorrect: error.incorrect,
                  phase: "password",
                });
                return;
              }
              setState({ failure: failureFromError(error), phase: "failed" });
            }
          };
          session.setPasswordHandler((password) => void loadPptx(password));
          await loadPptx();
          return;
        }
        if (descriptor.format === "xlsx") {
          const loadXlsx = async (password?: string) => {
            if (session.signal.aborted) return;
            setState({ phase: "loading", progress: 0.35 });
            try {
              const workbook = await openXlsxWorkbook({
                bytes,
                onLoading: (progress) => {
                  if (!session.signal.aborted) {
                    setState({ phase: "loading", progress });
                  }
                },
                password,
                session,
              });
              if (session.signal.aborted) return;
              session.setPasswordHandler(null);
              setState({
                format: "xlsx",
                phase: "ready",
                textIndex: {
                  cells: [],
                  complete: false,
                  sheetNames: workbook.sheetNames,
                  truncated: false,
                },
                workbook,
              });
              void extractXlsxText(workbook, session.signal)
                .then((textIndex) => {
                  if (session.signal.aborted) return;
                  setState((current) =>
                    current.phase === "ready" &&
                    current.format === "xlsx" &&
                    current.workbook === workbook
                      ? { ...current, textIndex }
                      : current,
                  );
                })
                .catch(() => undefined);
            } catch (error) {
              if (session.signal.aborted || isXlsxAbortError(error)) return;
              if (error instanceof XlsxPasswordFailure) {
                setState({
                  format: "xlsx",
                  incorrect: error.incorrect,
                  phase: "password",
                });
                return;
              }
              setState({ failure: failureFromError(error), phase: "failed" });
            }
          };
          session.setPasswordHandler((password) => void loadXlsx(password));
          await loadXlsx();
          return;
        }
        if (descriptor.format === "docx") {
          const loadDocx = async (password?: string) => {
            if (session.signal.aborted) return;
            setState({ phase: "loading", progress: 0.35 });
            try {
              const docx = await openDocxDocument({
                bytes,
                onLoading: (progress) => {
                  if (!session.signal.aborted) {
                    setState({ phase: "loading", progress });
                  }
                },
                password,
                session,
              });
              if (session.signal.aborted) return;
              session.setPasswordHandler(null);
              setState({
                docx,
                format: "docx",
                phase: "ready",
                textIndex: extractDocxText(docx.document),
              });
            } catch (error) {
              if (session.signal.aborted || isDocxAbortError(error)) return;
              if (error instanceof DocxPasswordFailure) {
                setState({
                  format: "docx",
                  incorrect: error.incorrect,
                  phase: "password",
                });
                return;
              }
              setState({ failure: failureFromError(error), phase: "failed" });
            }
          };
          session.setPasswordHandler((password) => void loadDocx(password));
          await loadDocx();
          return;
        }

        const pdf = await openPdfDocument({
          bytes,
          onLoading: (progress) => {
            if (!session.signal.aborted) {
              setState({ phase: "loading", progress });
            }
          },
          onPassword: (incorrect) => {
            if (!session.signal.aborted) {
              setState({ format: "pdf", incorrect, phase: "password" });
            }
          },
          session,
        });
        if (session.signal.aborted) return;
        const initialIndex = { complete: false, pages: [], truncated: false };
        setState({
          format: "pdf",
          pdf,
          phase: "ready",
          textIndex: initialIndex,
        });
        void extractPdfText(pdf, session.signal, (textIndex) => {
          if (session.signal.aborted) return;
          setState((current) =>
            current.phase === "ready" &&
            current.format === "pdf" &&
            current.pdf === pdf
              ? { ...current, textIndex }
              : current,
          );
        }).catch(() => undefined);
      } catch (error) {
        if (session.signal.aborted || isAbortError(error)) return;
        setState({ failure: failureFromError(error), phase: "failed" });
      }
    })();

    return () => {
      if (sessionRef.current === session) sessionRef.current = null;
      void documentSessionCoordinator.release(session);
    };
  }, [retryKey, stableTarget, targetKey]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void subscribeDocumentInvalidated(stableTarget, (refresh) => {
      if (refresh) {
        setRetryKey((key) => key + 1);
        return;
      }
      sessionRef.current?.checkSource();
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [stableTarget]);

  const updateViewState = useCallback(
    (
      update:
        | DocumentViewState
        | ((current: DocumentViewState) => DocumentViewState),
    ) => {
      setViewState((current) => {
        const next = typeof update === "function" ? update(current) : update;
        sessionRef.current?.setViewState(next);
        return next;
      });
    },
    [],
  );

  const externalOpen = useMemo<ExternalOpenBinding>(
    () => ({
      target: documentExternalOpenTarget(stableTarget, () =>
        setExternalOpenError(null),
      ),
      onError: (error) => {
        console.error("Failed to open document externally:", error);
        setExternalOpenError("external_open_failed");
      },
    }),
    [stableTarget],
  );

  const prepareFullPageHandoff = useCallback(async () => {
    const session = sessionRef.current;
    if (session) {
      sessionRef.current = null;
      await documentSessionCoordinator.handoff(session);
    }
  }, []);

  const reportRendererError = useCallback((error: unknown) => {
    const session = sessionRef.current;
    if (session) {
      sessionRef.current = null;
      void documentSessionCoordinator.release(session);
    }
    setState({ failure: failureFromError(error), phase: "failed" });
  }, []);

  const registerRendererDisposer = useCallback((disposer: () => void) => {
    const session = sessionRef.current;
    if (!session) {
      disposer();
      return () => undefined;
    }
    return session.addDisposer(disposer);
  }, []);

  return {
    externalOpenError,
    externalOpen,
    prepareFullPageHandoff,
    registerRendererDisposer,
    reportRendererError,
    retry: () => setRetryKey((key) => key + 1),
    // Facts of a changed or missing file are stale.
    source:
      state.phase === "failed" &&
      (state.failure.kind === "source_changed" ||
        state.failure.kind === "source_missing")
        ? null
        : source,
    state,
    submitPassword: (password: string) =>
      sessionRef.current?.submitPassword(password),
    updateViewState,
    viewState,
  };
}

export function failureFromError(error: unknown): DocumentFailure {
  if (error instanceof PdfRuntimeFailure) {
    return { detail: error.message, kind: error.kind };
  }
  if (error instanceof DocxRuntimeFailure) {
    return { detail: error.message, kind: error.kind };
  }
  if (error instanceof XlsxRuntimeFailure) {
    return { detail: error.message, kind: error.kind };
  }
  if (error instanceof PptxRuntimeFailure) {
    return { detail: error.message, kind: error.kind };
  }
  if (isDocumentFailure(error)) return error;
  return {
    detail: error instanceof Error ? error.message : String(error),
    kind: "renderer_error",
  };
}

function isDocumentFailure(value: unknown): value is DocumentFailure {
  return (
    typeof value === "object" &&
    value !== null &&
    "kind" in value &&
    typeof value.kind === "string"
  );
}
