import { getRootOpeningEpoch } from "@/features/space";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import * as m from "@/paraglide/messages.js";
import { listenScopedSignal } from "@/platform/runtime/signals";
import {
  filePreferenceKey,
  type ExternalOpenBinding,
} from "@/features/external-open";
import { sessionNativeExternal } from "@/platform/content-source/content-source-api";
import type { ExternalAppDto } from "@/platform/project-openers";

import {
  documentExternalOpenTarget,
  loadDocumentBytes,
  loadDocumentDescriptor,
  releaseDocumentSource,
} from "../api/document-api";
import {
  type DocumentFailure,
  type DocumentSourceDescriptor,
  type DocumentTarget,
} from "../model/types";
import {
  HtmlDocumentError,
  inspectSessionHtmlSource,
  revokeDocumentPage,
  serveDocumentPage,
  setDocumentPageTheme,
  subscribeDocumentPageChanges,
  type HtmlDocumentFailure,
  type HtmlTheme,
} from "./html-document-api";

/** The largest source shown in «Исходник». */
export const HTML_SOURCE_LIMIT_BYTES = 2_000_000;

export type HtmlDocumentState =
  | { phase: "serving" }
  | {
      phase: "ready";
      viewportUrl: string;
      /** A new value loads the page again. */
      revision: number;
    }
  | { phase: "failed"; failure: HtmlDocumentFailure };

/**
 * One serving of the HTML file while the surface shows it: its own origin,
 * loaded again when a file of its root or the Svode theme changes, revoked
 * when the surface closes. A surface that names another file is another
 * instance, keyed by `documentTargetKey`.
 */
export function useHtmlDocument(stableTarget: DocumentTarget) {
  const theme = useEffectiveTheme();
  const themeRef = useRef(theme);
  const tokenRef = useRef<string | null>(null);
  const sessionHtml =
    stableTarget.kind === "local" ? stableTarget.sessionHtmlSource : undefined;
  const refreshSession = useRef<(() => void) | null>(null);
  const generationRef = useRef(0);
  const [state, setState] = useState<HtmlDocumentState>({ phase: "serving" });
  const [requestKey, setRequestKey] = useState(0);
  const [connectionLost, setConnectionLost] = useState(false);
  const [source, setSource] = useState<DocumentSourceDescriptor | null>(null);
  const [externalOpenError, setExternalOpenError] = useState<string | null>(
    null,
  );

  const retire = useCallback(() => {
    generationRef.current += 1;
    tokenRef.current = null;
    setSource(null);
  }, []);

  useEffect(
    () => () => {
      if (source) void releaseDocumentSource(source);
    },
    [source],
  );

  useEffect(() => {
    if (connectionLost) return;
    let cancelled = false;
    const generation = ++generationRef.current;
    const owned = () => !cancelled && generationRef.current === generation;
    const current = () =>
      owned() &&
      (!sessionHtml || getRootOpeningEpoch() === sessionHtml.openingEpoch);
    let inspectionRevision = 0;
    let issuedToken: string | null = null;
    let unlisten: (() => void) | null = null;

    const terminalSession = () => {
      if (!owned()) return;
      if (issuedToken) revokeDocumentPage(issuedToken);
      issuedToken = null;
      refreshSession.current = null;
      retire();
      setState({
        phase: "failed",
        failure: { kind: "refused", reason: "source_inaccessible" },
      });
    };
    const epochWatch = sessionHtml
      ? window.setInterval(() => {
          if (owned() && !current()) terminalSession();
        }, 250)
      : undefined;
    const fail = (error: unknown) => {
      if (!current()) return;
      setSource(null);
      setState({ phase: "failed", failure: failureOf(error) });
    };
    // The facts of the file, for ⓘ and the source; a missing or refused
    // file replaces the page.
    const inspect = async () => {
      const ticket = ++inspectionRevision;
      try {
        const descriptor = sessionHtml
          ? await inspectSessionHtmlSource(stableTarget, issuedToken ?? "")
          : await loadDocumentDescriptor(stableTarget);
        if (current() && ticket === inspectionRevision) {
          setSource(descriptor);
          return true;
        }
        void releaseDocumentSource(descriptor);
        return false;
      } catch (error) {
        if (current() && ticket === inspectionRevision) throw error;
        return false;
      }
    };

    void (async () => {
      try {
        if (!current()) {
          if (sessionHtml) terminalSession();
          return;
        }
        const servedTheme = themeRef.current;
        const serving = await serveDocumentPage(stableTarget, servedTheme);
        if (!current()) {
          revokeDocumentPage(serving.capabilityToken);
          return;
        }
        issuedToken = serving.capabilityToken;
        tokenRef.current = serving.capabilityToken;
        if (themeRef.current !== servedTheme) {
          await setDocumentPageTheme(serving.capabilityToken, themeRef.current);
          // The cleanup revoked this serving meanwhile.
          if (!current()) return;
        }
        setState({
          phase: "ready",
          viewportUrl: serving.viewportUrl,
          revision: 0,
        });
        const stop = await subscribeDocumentPageChanges(
          serving.capabilityToken,
          (invalid) => {
            if (!owned()) return;
            if (sessionHtml && (invalid || !current())) {
              terminalSession();
              return;
            }
            if (!current()) return;
            if (invalid) {
              retire();
              setState({ phase: "serving" });
              setRequestKey((key) => key + 1);
              return;
            }
            void inspect().then((inspected) => {
              if (!current() || !inspected) return;
              // A file that is back shows its page again.
              setState((current) =>
                current.phase === "ready"
                  ? { ...current, revision: current.revision + 1 }
                  : {
                      phase: "ready",
                      viewportUrl: serving.viewportUrl,
                      revision: 0,
                    },
              );
            }, fail);
          },
        );
        if (!current()) stop();
        else {
          unlisten = stop;
          if (sessionHtml)
            refreshSession.current = () => {
              if (!current() || !issuedToken) return;
              void inspect().then((inspected) => {
                if (current() && inspected)
                  setState((previous) =>
                    previous.phase === "ready"
                      ? { ...previous, revision: previous.revision + 1 }
                      : {
                          phase: "ready",
                          viewportUrl: serving.viewportUrl,
                          revision: 0,
                        },
                  );
              }, fail);
            };
          await inspect();
        }
      } catch (error) {
        fail(error);
      }
    })();

    return () => {
      cancelled = true;
      if (epochWatch !== undefined) window.clearInterval(epochWatch);
      refreshSession.current = null;
      unlisten?.();
      if (tokenRef.current === issuedToken) tokenRef.current = null;
      if (issuedToken) revokeDocumentPage(issuedToken);
    };
  }, [stableTarget, requestKey, connectionLost, retire, sessionHtml]);

  const projectPath =
    stableTarget.kind === "local"
      ? stableTarget.sourceScope?.projectPath
      : stableTarget.projectPath;
  useEffect(() => {
    if (!projectPath) return;
    let closed = false;
    let unlisten: (() => void) | undefined;
    void listenScopedSignal(
      { kind: "project", project: projectPath },
      (signal) => {
        if (closed) return;
        if (
          signal.name === "runtime:refresh" &&
          signal.payload.projectPath === projectPath
        ) {
          retire();
          setConnectionLost(false);
          setState({ phase: "serving" });
          setRequestKey((key) => key + 1);
        }
        if (
          signal.name === "runtime:connection" &&
          signal.payload.projectPath === projectPath
        ) {
          if (
            ["connected", "restarted"].includes(signal.payload.status.phase)
          ) {
            setConnectionLost(false);
            return;
          }
          setConnectionLost(true);
          retire();
          setState({
            phase: "failed",
            failure: {
              kind: "refused",
              reason: "runtime_unavailable",
              detail: m.page_save_reason_disconnected(),
            },
          });
        }
      },
    ).then((stop) => {
      if (closed) stop();
      else unlisten = stop;
    });
    return () => {
      closed = true;
      unlisten?.();
    };
  }, [projectPath, retire]);

  // The theme comes into the page on its next load.
  useEffect(() => {
    if (themeRef.current === theme) return;
    themeRef.current = theme;
    const token = tokenRef.current;
    if (!token) return;
    void setDocumentPageTheme(token, theme).then(
      () => {
        if (tokenRef.current !== token) return;
        setState((current) =>
          current.phase === "ready"
            ? { ...current, revision: current.revision + 1 }
            : current,
        );
      },
      (error: unknown) => {
        console.error("Failed to set the theme of an HTML Document:", error);
      },
    );
  }, [theme]);

  const reload = useCallback(() => {
    if (sessionHtml) {
      refreshSession.current?.();
      return;
    }
    retire();
    setState({ phase: "serving" });
    setRequestKey((key) => key + 1);
  }, [retire, sessionHtml]);

  const nativeSessionToken =
    sessionHtml && source?.nativeOpen ? source.capabilityToken : undefined;
  const externalOpen = useMemo<ExternalOpenBinding>(
    () => ({
      target: nativeSessionToken
        ? {
            preferenceKey: filePreferenceKey(stableTarget.path),
            listApps: () =>
              sessionNativeExternal<ExternalAppDto[]>(nativeSessionToken, {
                kind: "list",
              }),
            open: (appId) => {
              setExternalOpenError(null);
              return sessionNativeExternal<void>(nativeSessionToken, {
                kind: "open",
                appId,
              });
            },
            reveal: () =>
              sessionNativeExternal<void>(nativeSessionToken, {
                kind: "reveal",
              }),
          }
        : documentExternalOpenTarget(stableTarget, () =>
            setExternalOpenError(null),
          ),
      onError: (error) => {
        console.error("Failed to open document externally:", error);
        setExternalOpenError("external_open_failed");
      },
    }),
    [stableTarget, nativeSessionToken],
  );

  return {
    externalOpen,
    externalOpenError,
    reload,
    source,
    state,
  };
}

export type HtmlSourceState =
  | { phase: "loading" }
  | { phase: "ready"; text: string }
  | { phase: "too_large" }
  | { phase: "failed" };

/** The text of the file as it is on disk, read again when it changes. */
export function useHtmlSource(
  stableTarget: DocumentTarget,
  source: DocumentSourceDescriptor | null,
  refused: boolean,
) {
  const [read, setRead] = useState<{
    generation: string;
    state: HtmlSourceState;
  } | null>(null);
  const generation = source?.generation ?? null;
  const encoding = source?.encoding;
  const tooLarge =
    refused || (source !== null && source.sizeBytes > HTML_SOURCE_LIMIT_BYTES);

  useEffect(() => {
    if (tooLarge || generation === null) return;
    let cancelled = false;
    const controller = new AbortController();
    void loadDocumentBytes(
      stableTarget,
      source ?? generation,
      controller.signal,
    ).then(
      (bytes) => {
        if (cancelled) return;
        setRead({
          generation,
          state: { phase: "ready", text: decodeSource(bytes, encoding) },
        });
      },
      () => {
        if (!cancelled) setRead({ generation, state: { phase: "failed" } });
      },
    );
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [encoding, generation, source, stableTarget, tooLarge]);

  if (tooLarge) return { phase: "too_large" } satisfies HtmlSourceState;
  return read !== null && read.generation === generation
    ? read.state
    : ({ phase: "loading" } satisfies HtmlSourceState);
}

/**
 * The text in the encoding its page is served with (Stage 11 `06` H2); a
 * label the Encoding Standard does not know reads as UTF-8.
 */
function decodeSource(bytes: Uint8Array, encoding: string | undefined) {
  try {
    return new TextDecoder(encoding ?? "utf-8").decode(bytes);
  } catch {
    return new TextDecoder().decode(bytes);
  }
}

/** The theme Svode shows now, as the class on the document element. */
function useEffectiveTheme(): HtmlTheme {
  const [theme, setTheme] = useState(readEffectiveTheme);
  useEffect(() => {
    const root = document.documentElement;
    const observer = new MutationObserver(() => setTheme(readEffectiveTheme()));
    observer.observe(root, { attributeFilter: ["class"], attributes: true });
    return () => observer.disconnect();
  }, []);
  return theme;
}

function readEffectiveTheme(): HtmlTheme {
  return document.documentElement.classList.contains("dark") ? "dark" : "light";
}

function failureOf(error: unknown): HtmlDocumentFailure {
  if (error instanceof HtmlDocumentError) return error.failure;
  // The descriptor reports the failures of other Documents.
  const kind = (error as Partial<DocumentFailure> | null)?.kind;
  if (kind === "source_missing") return { kind: "missing" };
  if (kind === "resource_limit") {
    return { kind: "refused", reason: "resource_limit" };
  }
  return { kind: "refused", reason: "source_inaccessible" };
}
