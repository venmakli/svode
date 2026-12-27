import {
  lazy,
  Suspense,
  useCallback,
  useRef,
  useEffect,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import {
  useOpenArtifact,
  type ArtifactRegistryKind,
} from "@/features/artifact";
import {
  ChatAttachmentOpenerContext,
  ChatHeldMediaOpenerContext,
  chatMediaFile,
  locateChatAttachment,
  useSessionFileViewer,
  type OpenChatHeldMedia,
  type ChatAttachment,
  type ChatAttachmentLocation,
} from "@/features/agent-sessions";
import { ChangesControl, fileChangesTarget } from "@/features/changes";
import { htmlDocumentApp, localHtmlDocumentFile } from "@/features/document";
import type { LocalDocumentFile } from "@/features/document/app-shell";
import { usePeekNavigation } from "@/features/scope-surfaces";
import type { HeldMedia, LocalMediaFile } from "@/features/media/app-shell";
import { getRootOpeningEpoch, useSpace } from "@/features/space";
import { openPath } from "@/platform/native/shell";
import { openArtifactInApp } from "@/platform/project-openers";
import { toast } from "sonner";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { PeekSheet } from "@/shared/ui/peek-sheet";
import { chatAttachmentRoute, htmlRoute } from "./chat-attachment-route";
import { CompactScopePeek } from "./compact-scope-peek";

const DocumentSurface = lazy(async () => ({
  default: (await import("@/features/document/app-shell")).DocumentSurface,
}));
const MediaSurface = lazy(async () => ({
  default: (await import("@/features/media/app-shell")).MediaSurface,
}));

type AttachmentPeekTarget =
  | {
      kind: ArtifactRegistryKind;
      attachment: ChatAttachment;
      location: ChatAttachmentLocation;
      projectPath: string;
      /** Media and documents name the project root without a Space id. */
      registeredSpaceId: string | null;
      /** The owner peek of an App opens on that App. */
      surfaceId?: "app";
    }
  /** A media file outside the project, only to view it (DF-233 R2). */
  | { kind: "local-media"; attachment: ChatAttachment; file: LocalMediaFile }
  /** An HTML file outside the project, only to view it (Stage 11 `06` H1). */
  | {
      kind: "local-document";
      attachment: ChatAttachment;
      file: LocalDocumentFile;
    }
  /** Media of the chat without a file, or an image by its address (R2). */
  | { kind: "held-media"; media: HeldMedia; signal?: AbortSignal }
  | { kind: "session-file"; attachment: ChatAttachment };

/**
 * Opens the attachment badges of the chat by `chatAttachmentRoute`: a peek
 * over the chat — over the session peek as its child — or the system app.
 * Media the chat holds without a file opens in the same peek too.
 */
export function ChatAttachmentPeekProvider({
  children,
}: {
  children: ReactNode;
}) {
  const [target, setTarget] = useState<AttachmentPeekTarget | null>(null);
  // Where the opening came from, e.g. the badge: the peek returns focus there.
  const sourceRef = useRef<HTMLElement | null>(null);
  const fallbackRef = useRef<HTMLElement | null>(null);
  const rememberSource = () => {
    fallbackRef.current = null;
    const focused = document.activeElement;
    sourceRef.current =
      focused instanceof HTMLElement && focused !== document.body
        ? focused
        : null;
  };
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const spaces = useSpace((state) => state.spaces);
  const activeRootId = useSpace((state) => state.activeRootId);

  const projectPath = rootSpaces.find(
    (space) => space.id === activeRootId,
  )?.path;
  const open = useCallback(
    async (attachment: ChatAttachment) => {
      // Retained session sources get their own exact viewer in 3.9g.1;
      // they can never be passed to the local shell as a path.
      if (attachment.sessionFile) {
        rememberSource();
        setTarget({ kind: "session-file", attachment });
        return;
      }
      if (attachment.source === "retained" || attachment.source === "session" || isRemoteCopyKey(attachment.path)) return;
      if (attachment.sourceProject && attachment.sourceProject !== projectPath) return;
      if (attachment.openingEpoch !== undefined && attachment.openingEpoch !== getRootOpeningEpoch()) return;
      rememberSource();
      // A device draft file remains on this device even while the chosen
      // artifact copy is remote. It is not an issued remote project path.
      const location = attachment.source === "device" && isRemoteCopyKey(activeRootId)
        ? null
        : locateChatAttachment(attachment.path, [...rootSpaces, ...spaces]);
      const found = chatAttachmentRoute(attachment.path, location);
      const route =
        found.kind === "html"
          ? htmlRoute(
              found.location,
              await htmlDocumentApp({
                projectPath: projectPath ?? found.location.spacePath,
                spaceId:
                  found.location.spaceId === activeRootId
                    ? null
                    : found.location.spaceId,
                path: found.location.path,
              }).catch(() => null),
            )
          : found;
      // The prepared Project owns source bytes. Only an explicitly picked
      // device file may enter the unscoped local preview adapters; a session
      // file must have used the guarded branch above.
      if (
        isHostOwnedProject(projectPath) && attachment.source !== "device" &&
        (route.kind === "local-media" || route.kind === "local-document")
      ) return;
      switch (route.kind) {
        case "system":
          if (attachment.source !== "device" && (attachment.source === "host" || isHostOwnedProject(projectPath) || (location && projectPath))) {
            // The same registered artifact may still open in its system app.
            // Neither an outside history path nor an external copy key can
            // bypass exact native proof by entering the device shell.
            if (!location || !projectPath || isRemoteCopyKey(projectPath)) {
              toast.error(m.sessions_chat_source_unavailable());
              return;
            }
            void openArtifactInApp({ ownerRoot: location.spacePath, canonicalArtifactPath: attachment.path, projectPath }, null).catch(() => toast.error(m.sessions_chat_source_unavailable()));
            return;
          }
          void openPath(attachment.path);
          return;
        case "local-media":
          setTarget({
            kind: "local-media",
            attachment,
            file: chatMediaFile(attachment.path),
          });
          return;
        case "local-document":
          setTarget({
            kind: "local-document",
            attachment,
            file: localHtmlDocumentFile(attachment.path),
          });
          return;
        default: {
          const root = rootSpaces.find(
            ({ id }) => id === route.location.spaceId,
          );
          setTarget({
            kind: route.kind,
            attachment,
            location: route.location,
            projectPath: root?.path ?? projectPath ?? route.location.spacePath,
            surfaceId: route.surfaceId,
            registeredSpaceId: root ? null : route.location.spaceId,
          });
        }
      }
    },
    [activeRootId, projectPath, rootSpaces, spaces],
  );

  const openHeld = useCallback<OpenChatHeldMedia>((media, origin) => {
    rememberSource();
    fallbackRef.current = origin?.fallback ?? null;
    setTarget({ kind: "held-media", media, signal: origin?.signal });
  }, []);
  useEffect(() => {
    if (target?.kind !== "held-media" || !target.signal) return;
    const { signal } = target;
    const close = () => setTarget((active) => active === target ? null : active);
    if (signal.aborted) close();
    else signal.addEventListener("abort", close);
    return () => signal.removeEventListener("abort", close);
  }, [target]);

  return (
    <ChatAttachmentOpenerContext.Provider
      value={(attachment) => void open(attachment)}
    >
      <ChatHeldMediaOpenerContext.Provider value={openHeld}>
        {children}
        <ChatAttachmentPeek
          target={target}
          sourceRef={sourceRef}
          fallbackRef={fallbackRef}
          onClose={() => setTarget(null)}
        />
      </ChatHeldMediaOpenerContext.Provider>
    </ChatAttachmentOpenerContext.Provider>
  );
}

function ChatAttachmentPeek({
  target: requested,
  sourceRef,
  fallbackRef,
  onClose,
}: {
  target: AttachmentPeekTarget | null;
  /** The element focused when the peek opened, to return focus to. */
  sourceRef: RefObject<HTMLElement | null>;
  fallbackRef: RefObject<HTMLElement | null>;
  onClose: () => void;
}) {
  const navigation = usePeekNavigation(requested, (target) =>
    target.kind === "held-media"
      ? `held\0${target.media.key}`
      : target.kind === "session-file" ? `${JSON.stringify(target.attachment.sessionFile)}\0${target.attachment.openingEpoch}` : target.attachment.path,
  );
  const { target, leave } = navigation;
  const openArtifact = useOpenArtifact();
  const close = () => {
    navigation.dismiss();
    onClose();
  };
  // Expand hands focus to the main area instead of the source.
  const closeToMain = () => {
    sourceRef.current = null;
    close();
  };

  return (
    <PeekSheet
      open={Boolean(target)}
      title={
        (target?.kind === "held-media"
          ? target.media.name
          : target?.attachment.name) ?? ""
      }
      onRequestClose={() => void leave(() => close(), "close")}
      onCloseAutoFocus={(event) => {
        const source = sourceRef.current?.isConnected ? sourceRef.current : fallbackRef.current;
        fallbackRef.current = null;
        sourceRef.current = null;
        if (!source?.isConnected) return;
        event.preventDefault();
        source.focus({ preventScroll: true });
      }}
    >
      {target?.kind === "page" ? (
        <CompactScopePeek
          key={navigation.sessionKey}
          path={target.location.path}
          surfaceId={target.surfaceId}
          spaceId={target.location.spaceId}
          spacePath={target.location.spacePath}
          projectPath={target.projectPath}
          sessionKey={navigation.sessionKey}
          fallbackTitle={target.attachment.name}
          registerNavigationGuard={navigation.registerNavigationGuard}
          dismiss={close}
          onExpand={(openFull) =>
            void leave(async () => {
              if (await openFull()) closeToMain();
            }, "expand")
          }
          onClose={() => void leave(() => close(), "close")}
        />
      ) : target?.kind === "local-media" ? (
        <Suspense fallback={<Skeleton className="m-6 h-48" />}>
          <MediaSurface file={target.file} onClose={close} />
        </Suspense>
      ) : target?.kind === "local-document" ? (
        <Suspense fallback={<Skeleton className="m-6 h-48" />}>
          <DocumentSurface file={target.file} onClose={close} />
        </Suspense>
      ) : target?.kind === "session-file" ? (
        <SessionFilePeek key={navigation.sessionKey} attachment={target.attachment} onClose={close} />
      ) : target?.kind === "held-media" ? (
        <Suspense fallback={<Skeleton className="m-6 h-48" />}>
          <MediaSurface key={navigation.sessionKey} held={target.media} onClose={close} />
        </Suspense>
      ) : target ? (
        <Suspense fallback={<Skeleton className="m-6 h-48" />}>
          {(() => {
            const Surface =
              target.kind === "document" ? DocumentSurface : MediaSurface;
            return (
              <Surface
                path={target.location.path}
                projectPath={target.projectPath}
                spaceId={target.registeredSpaceId}
                spacePath={target.location.spacePath}
                changes={
                  <ChangesControl
                    origin="peek"
                    target={fileChangesTarget({
                      spacePath: target.location.spacePath,
                      projectPath: target.projectPath,
                      path: target.location.path,
                    })}
                  />
                }
                onClose={close}
                onOpenFullPage={() => {
                  closeToMain();
                  openArtifact({
                    path: target.location.path,
                    sourceShape: "file",
                    spaceId: target.registeredSpaceId,
                  });
                }}
              />
            );
          })()}
        </Suspense>
      ) : null}
    </PeekSheet>
  );
}


function SessionFilePeek({ attachment, onClose }: { attachment: ChatAttachment; onClose: () => void }) {
  const { state, retry, openNative } = useSessionFileViewer(attachment);
  if (state.phase !== "ready") return <div className="flex flex-col items-center justify-center gap-3 p-6 text-sm text-muted-foreground">
    <p role="status">{state.phase === "loading" ? m.sessions_chat_source_loading() : state.reason}</p>
    {state.phase === "failed" && <Button variant="outline" size="sm" onClick={retry}>{m.sessions_chat_source_retry()}</Button>}
    {openNative && <Button variant="outline" size="sm" onClick={openNative}>{m.sessions_chat_media_open_in_app()}</Button>}
    <Button variant="ghost" size="sm" onClick={onClose}>{m.peek_close()}</Button>
  </div>;
  return <Suspense fallback={<Skeleton className="m-6 h-48" />}>
    {state.viewer.kind === "media" ? <MediaSurface file={state.viewer.file} onClose={onClose} /> : <DocumentSurface file={state.viewer.file} onClose={onClose} />}
  </Suspense>;
}
