import { useCallback, useEffect, useState } from "react";
import { getRootOpeningEpoch, getSpaceSnapshot } from "@/features/space";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { AgentSessionKeyDto } from "../api/chat";
import { useSessionExecution } from "../../hooks/session-execution-context";
import { sessionExecutionCurrent } from "./use-session-file";
import {
  loadImage,
  loadLocalMedia,
  loadSessionMedia,
  localMediaFailure,
  mediaBlob,
  readMediaData,
  releaseLocalMedia,
} from "../api/media";
import type { ChatMedia } from "../model/media";

/** What a media tile shows (`08` R2, display of a file). */
export type MediaView =
  | { state: "loading" }
  | {
      state: "ready";
      url: string;
      /** Known before the image decodes, to reserve its place. */
      width: number | null;
      height: number | null;
    }
  /** The file is no longer there. */
  | { state: "missing" }
  | { state: "too_large" }
  /** The runtime let the data go under its bound. */
  | { state: "released" }
  /** A read or format error. */
  | { state: "error" };

/**
 * Reads a media for display while its tile is mounted: an image by its
 * address, the data the runtime holds, else the local file as a stream.
 * Nothing is written. `fail` marks a media the window could not decode.
 * Media of the text have no runtime data, so no session.
 */
export function useMediaView(
  session: AgentSessionKeyDto | null,
  media: ChatMedia,
): { view: MediaView; fail: () => void } {
  const [state, setState] = useState<{ key: string; view: MediaView } | null>(
    null,
  );
  const openingEpoch = getRootOpeningEpoch();
  const linked = useSessionExecution();
  const sessionAttachment = media.sessionAttachment;
  const linkedCurrent = sessionExecutionCurrent(
    linked,
    session,
    sessionAttachment?.sessionFile,
  );
  const runtimeCurrent = sessionExecutionCurrent(linked, session);
  const key = JSON.stringify([
    openingEpoch,
    session?.projectPath,
    session?.lease,
    session?.agent,
    session?.namespace,
    session?.sessionId,
    session?.assignment,
    media.key,
    sessionAttachment?.sessionFile,
    linked?.lease,
    linked?.participantId,
    linked?.instanceId,
    linked?.generation,
    linkedCurrent,
    runtimeCurrent,
  ]);
  const path = media.path;
  const itemId = media.data?.itemId ?? null;
  const segmentId = media.data?.segmentId ?? null;
  const url = media.url;

  useEffect(() => {
    let cancelled = false;
    let release: (() => void) | null = null;
    const settle = (view: MediaView) => {
      if (!cancelled) setState({ key, view });
    };
    const fromFile = async (): Promise<MediaView> => {
      if (!path) return { state: "error" };
      if (sessionAttachment?.sessionFile) {
        if (sessionAttachment.openingEpoch !== getRootOpeningEpoch()) return { state: "missing" };
        try {
          const outcome = await loadSessionMedia(sessionAttachment.sessionFile);
          if (cancelled || openingEpoch !== getRootOpeningEpoch()) {
            outcome.release();
            return { state: "missing" };
          }
          release = outcome.release;
          return {
            state: "ready",
            url: outcome.source.sourceUrl,
            width: outcome.source.width,
            height: outcome.source.height,
          };
        } catch (error) {
          return { state: localMediaFailure(error) };
        }
      }
      if (linked || session?.lease || isRemoteCopyKey(path) || isRemoteCopyKey(session?.sessionId) ||
          isHostOwnedProject(session?.projectPath ?? getSpaceSnapshot().activeRootPath))
        return { state: "missing" };
      const outcome = await loadLocalMedia(path);
      if (!outcome.ok) {
        return outcome.failure === "missing"
          ? { state: "missing" }
          : { state: outcome.failure };
      }
      const { source } = outcome;
      if (cancelled) releaseLocalMedia(source.token);
      else release = () => releaseLocalMedia(source.token);
      return {
        state: "ready",
        url: source.url,
        width: source.width,
        height: source.height,
      };
    };
    const load = async (): Promise<MediaView> => {
      if (url) {
        const { width, height } = await loadImage(url);
        return { state: "ready", url, width, height };
      }
      if (!linkedCurrent) return { state: "missing" };
      if (!itemId || !segmentId) return fromFile();
      if (!session || !runtimeCurrent)
        return path && sessionAttachment?.sessionFile ? fromFile() : { state: "missing" };
      const outcome = await readMediaData(session, itemId, segmentId);
      if (outcome.outcome === "available") {
        const url = URL.createObjectURL(
          mediaBlob(outcome.data, outcome.mimeType),
        );
        if (cancelled) URL.revokeObjectURL(url);
        else release = () => URL.revokeObjectURL(url);
        return { state: "ready", url, width: null, height: null };
      }
      if (
        outcome.outcome === "unavailable" &&
        outcome.reason !== "not_provided"
      ) {
        return { state: outcome.reason };
      }
      return path ? fromFile() : { state: "error" };
    };
    void load().then(settle, () => settle({ state: "error" }));
    return () => {
      cancelled = true;
      release?.();
    };
    // The session object identity is not part of the read.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, path, itemId, segmentId, url, session?.agent, session?.sessionId]);

  const fail = useCallback(
    () => setState({ key, view: { state: "error" } }),
    [key],
  );
  return {
    view: state?.key === key ? state.view : { state: "loading" },
    fail,
  };
}
