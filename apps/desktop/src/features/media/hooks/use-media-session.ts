import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { ExternalOpenBinding } from "@/features/external-open";
import { SingleFlightRefreshCoordinator } from "@/shared/lib/single-flight-refresh-coordinator";

import {
  checkMediaSource,
  loadMediaSource,
  mediaExternalOpenTarget,
  subscribeMediaInvalidated,
} from "../api/media-api";
import { MediaRuntimeSession, mediaSessionCoordinator } from "../model/session";
import {
  DEFAULT_MEDIA_VIEW_STATE,
  mediaTargetKey,
  type MediaFailure,
  type MediaRuntimeMetadata,
  type MediaSessionState,
  type MediaSourceDescriptor,
  type MediaTarget,
  type MediaViewState,
} from "../model/types";

const MEDIA_LOAD_TIMEOUT_MS = 15_000;
let nextSessionId = 1;

/** The surface keeps the target the same object while it names one file. */
export function useMediaSession(stableTarget: MediaTarget) {
  const targetKey = mediaTargetKey(stableTarget);
  const [retryKey, setRetryKey] = useState(0);
  const [state, setState] = useState<MediaSessionState>({
    phase: "resolving",
  });
  const [viewState, setViewState] = useState<MediaViewState>({
    ...DEFAULT_MEDIA_VIEW_STATE,
    playback: { ...DEFAULT_MEDIA_VIEW_STATE.playback },
  });
  const viewStateRef = useRef<MediaViewState>({
    ...DEFAULT_MEDIA_VIEW_STATE,
    playback: { ...DEFAULT_MEDIA_VIEW_STATE.playback },
  });
  const [externalOpenError, setExternalOpenError] = useState(false);
  const sessionRef = useRef<MediaRuntimeSession | null>(null);
  const sourceRef = useRef<MediaSourceDescriptor | null>(null);

  useEffect(() => {
    const session = new MediaRuntimeSession(nextSessionId++, targetKey);
    sessionRef.current = session;
    sourceRef.current = null;
    setExternalOpenError(false);
    setState({ phase: "resolving" });

    void (async () => {
      if (!(await mediaSessionCoordinator.activate(session))) return;
      const initialViewState = session.getViewState();
      viewStateRef.current = initialViewState;
      setViewState(initialViewState);
      try {
        const { source, release } = await loadMediaSource(stableTarget);
        if (session.signal.aborted) {
          await release();
          return;
        }
        session.addDisposer(release);
        if (source.family === "image" && !source.inlinePreview) {
          sessionRef.current = null;
          setState({
            failure: { kind: "external_only" },
            phase: "failed",
          });
          void mediaSessionCoordinator.release(session);
          return;
        }
        sourceRef.current = source;
        // An invalidation is only a hint: the file changed when its
        // generation did. Events during a check are checked after it.
        const sourceCheck = new SingleFlightRefreshCoordinator<void>({
          debounceMs: 0,
          load: () => checkMediaSource(stableTarget, source),
          onFailure: (error) => {
            if (sessionRef.current !== session || session.signal.aborted) {
              return;
            }
            sessionRef.current = null;
            sourceRef.current = null;
            setState({ failure: asMediaFailure(error), phase: "failed" });
            void mediaSessionCoordinator.release(session);
          },
          onSuccess: () => undefined,
        });
        session.addDisposer(() => sourceCheck.dispose());
        session.setSourceCheck(() => void sourceCheck.invalidate());
        setState({ phase: "loading", source });
        session.setLoadTimeout(() => {
          if (sessionRef.current !== session) return;
          sessionRef.current = null;
          sourceRef.current = null;
          setState({
            failure: {
              kind:
                source.family !== "image" && source.requiresRangeRequests
                  ? "unusable_range"
                  : source.family === "image"
                    ? "runtime_error"
                    : "playback_error",
            },
            phase: "failed",
          });
          void mediaSessionCoordinator.release(session);
        }, MEDIA_LOAD_TIMEOUT_MS);
      } catch (error) {
        if (session.signal.aborted) return;
        sessionRef.current = null;
        setState({ failure: asMediaFailure(error), phase: "failed" });
        void mediaSessionCoordinator.release(session);
      }
    })();

    return () => {
      if (sessionRef.current === session) sessionRef.current = null;
      if (sourceRef.current?.capabilityToken) sourceRef.current = null;
      void mediaSessionCoordinator.release(session);
    };
  }, [retryKey, stableTarget, targetKey]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void subscribeMediaInvalidated(stableTarget, (refresh) => {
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
      update: MediaViewState | ((current: MediaViewState) => MediaViewState),
    ) => {
      const next =
        typeof update === "function" ? update(viewStateRef.current) : update;
      viewStateRef.current = next;
      sessionRef.current?.setViewState(next);
      setViewState(next);
    },
    [],
  );

  const markReady = useCallback(
    (source: MediaSourceDescriptor, metadata?: MediaRuntimeMetadata) => {
      const session = sessionRef.current;
      if (
        !session ||
        session.signal.aborted ||
        sourceRef.current?.capabilityToken !== source.capabilityToken
      ) {
        return;
      }
      session.clearLoadTimeout();
      const readySource = metadata
        ? {
            ...source,
            durationSeconds: metadata.durationSeconds ?? source.durationSeconds,
            height: metadata.height ?? source.height,
            width: metadata.width ?? source.width,
          }
        : source;
      sourceRef.current = readySource;
      setState({ phase: "ready", source: readySource });
    },
    [],
  );

  const reportSourceFailure = useCallback(
    async (source: MediaSourceDescriptor, defaultFailure: MediaFailure) => {
      const session = sessionRef.current;
      if (
        !session ||
        session.signal.aborted ||
        sourceRef.current?.capabilityToken !== source.capabilityToken
      ) {
        return;
      }
      let failure = defaultFailure;
      try {
        await checkMediaSource(stableTarget, source);
      } catch (error) {
        failure = asMediaFailure(error);
      }
      if (sessionRef.current !== session || session.signal.aborted) return;
      sessionRef.current = null;
      sourceRef.current = null;
      setState({ failure, phase: "failed" });
      void mediaSessionCoordinator.release(session);
    },
    [stableTarget],
  );

  const reportImageError = useCallback(
    (source: MediaSourceDescriptor) =>
      reportSourceFailure(source, { kind: "malformed" }),
    [reportSourceFailure],
  );

  const reportPlaybackError = useCallback(
    (source: MediaSourceDescriptor, failure: MediaFailure) =>
      reportSourceFailure(source, failure),
    [reportSourceFailure],
  );

  const externalOpen = useMemo<ExternalOpenBinding | null>(() => {
    const target = mediaExternalOpenTarget(stableTarget, {
      beforeOpen: async () => {
        await sessionRef.current?.suspendForExternalOpen();
      },
      onAttempt: () => setExternalOpenError(false),
    });
    if (!target) return null;
    return {
      target,
      onError: (error) => {
        console.error("Failed to open media externally:", error);
        setExternalOpenError(true);
      },
    };
  }, [stableTarget]);

  const prepareFullPageHandoff = useCallback(async () => {
    const session = sessionRef.current;
    if (!session) return;
    await session.suspendForExternalOpen();
    if (sessionRef.current !== session || session.signal.aborted) return;
    sessionRef.current = null;
    sourceRef.current = null;
    await mediaSessionCoordinator.handoff(session);
  }, []);

  const registerRendererDisposer = useCallback(
    (disposer: () => void | Promise<void>) => {
      const session = sessionRef.current;
      if (!session) {
        void disposer();
        return () => undefined;
      }
      return session.addDisposer(disposer);
    },
    [],
  );

  const registerExternalSuspender = useCallback(
    (suspender: () => void | Promise<void>) =>
      sessionRef.current?.addExternalSuspender(suspender) ?? (() => undefined),
    [],
  );

  return {
    externalOpenError,
    markReady,
    externalOpen,
    prepareFullPageHandoff,
    registerExternalSuspender,
    registerRendererDisposer,
    reportImageError,
    reportPlaybackError,
    retry: () => setRetryKey((key) => key + 1),
    state,
    updateViewState,
    viewState,
  };
}

function asMediaFailure(error: unknown): MediaFailure {
  if (isMediaFailure(error)) return error;
  return {
    detail: error instanceof Error ? error.message : String(error),
    kind: "runtime_error",
  };
}

function isMediaFailure(value: unknown): value is MediaFailure {
  return (
    typeof value === "object" &&
    value !== null &&
    "kind" in value &&
    typeof value.kind === "string"
  );
}
