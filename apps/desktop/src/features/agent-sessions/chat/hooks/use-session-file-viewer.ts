import { useEffect, useState } from "react";
import { getRootOpeningEpoch } from "@/features/space";
import {
  isHostOwnedProject,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import { toast } from "sonner";
import type {
  LocalDocumentFile,
  DocumentSourceDescriptor,
} from "@/features/document/app-shell";
import type { LocalMediaFile } from "@/features/media/app-shell";
import { filePreferenceKey } from "@/features/external-open";
import type { MediaSourceSessionDto } from "@/platform/media/media-api";
import {
  issueSessionContentSource,
  openObservedSessionFile,
  sessionNativeExternal,
  revokeContentSource,
  type ContentSourceHandle,
} from "@/platform/content-source/content-source-api";
import type { Attachment } from "../model/attachments";
import * as m from "@/paraglide/messages.js";

type Facts = (DocumentSourceDescriptor | MediaSourceSessionDto) &
  ContentSourceHandle & { displayName: string };
type Viewer =
  | { kind: "document"; file: LocalDocumentFile }
  | { kind: "media"; file: LocalMediaFile };
type State =
  | { phase: "loading" }
  | { phase: "failed"; reason: string; nativeOpen: boolean }
  | { phase: "ready"; viewer: Viewer };

function failure(error: unknown): string {
  if (error && typeof error === "object" && "kind" in error) {
    if ("reason" in error && error.reason === "session_html_unavailable")
      return m.sessions_chat_source_html_unavailable();
    if (error.kind === "capability_unavailable")
      return m.runtime_error_remote_surface_update_host();
    if (error.kind === "unsupported_format" || error.kind === "external_only")
      return m.sessions_chat_source_unsupported();
    if (error.kind === "source_unavailable" || error.kind === "lfs_unavailable")
      return m.media_source_unavailable_description();
    if (error.kind === "resource_limit")
      return m.sessions_chat_media_too_large();
  }
  return m.sessions_chat_source_unavailable();
}

function nativeEligibleFailure(error: unknown): boolean {
  return Boolean(
    error &&
    typeof error === "object" &&
    "kind" in error &&
    ["unsupported_format", "external_only", "resource_limit"].includes(
      String(error.kind),
    ),
  );
}

function release(source: Facts) {
  void revokeContentSource(source).catch(() => undefined);
}

/** The opened observation owns one source handoff, not a new file viewer.
 * Dispose an unconsumed descriptor and any superseded issue response. */
export function useSessionFileViewer(attachment: Attachment) {
  const [attempt, setAttempt] = useState(0);
  const [result, setResult] = useState<{
    attachment: Attachment;
    attempt: number;
    state: State;
  } | null>(null);
  const state: State =
    result?.attachment === attachment && result.attempt === attempt
      ? result.state
      : { phase: "loading" };
  useEffect(() => {
    let disposed = false;
    let initial: Facts | undefined;
    const current = () =>
      !disposed && getRootOpeningEpoch() === attachment.openingEpoch;
    const admit = async (): Promise<Facts> => {
      if (!current() || !attachment.sessionFile)
        throw { kind: "source_changed" };
      const source = await issueSessionContentSource<Facts>(
        attachment.sessionFile,
      );
      if (!current()) {
        release(source);
        throw { kind: "source_changed" };
      }
      return source;
    };
    void admit()
      .then((source) => {
        if (!current()) {
          release(source);
          return;
        }
        initial = source;
        let externalSource = source;
        const take = async () => {
          const pending = initial;
          initial = undefined;
          if (!current()) {
            if (pending) release(pending);
            throw { kind: "source_changed" };
          }
          externalSource = pending ?? (await admit());
          return externalSource;
        };
        const externalOpen = {
          preferenceKey: filePreferenceKey(source.displayName),
          listApps: () =>
            source.nativeOpen && current()
              ? sessionNativeExternal<
                  import("@/platform/project-openers").ExternalAppDto[]
                >(externalSource.capabilityToken, { kind: "list" })
              : Promise.resolve([]),
          open: (appId: string | null) =>
            source.nativeOpen && current()
              ? sessionNativeExternal<void>(externalSource.capabilityToken, {
                  kind: "open",
                  appId,
                })
              : Promise.reject(new Error(m.sessions_chat_source_unavailable())),
          ...(source.nativeOpen
            ? {
                reveal: () =>
                  current()
                    ? sessionNativeExternal<void>(
                        externalSource.capabilityToken,
                        { kind: "reveal" },
                      )
                    : Promise.reject(
                        new Error(m.sessions_chat_source_unavailable()),
                      ),
              }
            : {}),
        };
        const viewer: Viewer =
          "family" in source
            ? {
                kind: "media",
                file: {
                  path: source.displayName,
                  sessionSourceKey: source.capabilityToken,
                  sessionNativeOpen: source.nativeOpen,
                  externalOpen,
                  createSource: async () => {
                    const next = await take();
                    if (!("family" in next)) {
                      release(next);
                      throw { kind: "source_changed" };
                    }
                    return next;
                  },
                },
              }
            : {
                kind: "document",
                file: {
                  path: source.displayName,
                  sessionSourceKey: source.capabilityToken,
                  sessionNativeOpen: source.nativeOpen,
                  externalOpen,
                  inspect: async () => {
                    const next = await take();
                    if ("family" in next) {
                      release(next);
                      throw { kind: "source_changed" };
                    }
                    return next;
                  },
                  read: async () => {
                    throw { kind: "source_changed" };
                  },
                },
              };
        setResult({ attachment, attempt, state: { phase: "ready", viewer } });
      })
      .catch((error: unknown) => {
        if (
          current() &&
          attachment.sessionFile &&
          error &&
          typeof error === "object" &&
          "reason" in error &&
          error.reason === "session_html_unavailable"
        ) {
          const name =
            "displayName" in error && typeof error.displayName === "string"
              ? error.displayName
              : attachment.name;
          const file: LocalDocumentFile = {
            path: name,
            sessionSourceKey: crypto.randomUUID(),
            sessionHtmlSource: {
              intent: attachment.sessionFile,
              openingEpoch: attachment.openingEpoch!,
            },
            inspect: async () => {
              throw { kind: "source_changed" };
            },
            read: async () => {
              throw { kind: "source_changed" };
            },
            externalOpen: {
              preferenceKey: filePreferenceKey(name),
              listApps: async () => [],
              open: async () => {
                throw new Error(m.sessions_chat_source_unavailable());
              },
            },
          };
          setResult({
            attachment,
            attempt,
            state: { phase: "ready", viewer: { kind: "document", file } },
          });
          return;
        }
        if (!disposed)
          setResult({
            attachment,
            attempt,
            state: {
              phase: "failed",
              reason: failure(error),
              nativeOpen: nativeEligibleFailure(error),
            },
          });
      });
    return () => {
      disposed = true;
      if (initial) release(initial);
    };
  }, [attachment, attempt]);
  const nativeCurrent = () =>
    Boolean(
      attachment.sessionFile &&
      attachment.openingEpoch === getRootOpeningEpoch() &&
      !isRemoteCopyKey(attachment.sessionFile.projectPath) &&
      (attachment.hostNativeOpen ||
        isHostOwnedProject(attachment.sessionFile.projectPath)),
    );
  return {
    state,
    retry: () => setAttempt((value) => value + 1),
    openNative:
      state.phase === "failed" && state.nativeOpen && nativeCurrent()
        ? () => {
            if (nativeCurrent() && attachment.sessionFile)
              void openObservedSessionFile(attachment.sessionFile).catch(() =>
                toast.error(m.sessions_chat_source_unavailable()),
              );
          }
        : undefined,
  };
}
