import { createContext, useContext } from "react";
import { getRootOpeningEpoch, getSpaceSnapshot } from "@/features/space";
import {
  isHostOwnedProject,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import { openObservedSessionFile } from "@/platform/content-source/content-source-api";
import { toast } from "sonner";
import type { HeldMedia } from "@/features/media/app-shell";
import { openInSystem } from "../api/attachments";
import type { AgentSessionKeyDto } from "../api/chat";
import { loadMediaData, openDataImage, openMediaData } from "../api/media";
import { attachmentOf } from "../model/attachments";
import { mediaFileName, type ChatMedia } from "../model/media";
import { dataImage } from "../model/text-media";
import { useOpenAttachment } from "./use-attachment-opener";
import { useSessionExecution } from "../../hooks/session-execution-context";
import * as m from "@/paraglide/messages.js";

/**
 * Opens media the window holds — without a file, a `data:` image, a shown
 * external image — in the media peek of the app shell (DF-233 R1, R2).
 */
export type OpenHeldMedia = (media: HeldMedia) => void;

export const HeldMediaOpenerContext = createContext<OpenHeldMedia | null>(null);

function mediaOpenFailed(error: unknown) {
  toast.error(
    m.sessions_chat_media_open_failed({
      message: error instanceof Error ? error.message : String(error),
    }),
  );
}

/**
 * Opens a media tile (DF-233 R1): a file by the badge rule — of the project
 * in the Attachments Peek, outside it in the peek with the media viewer —,
 * an image, a video or an audio without a file and an image by its address
 * in the media peek, nothing written. Another file without a file opens
 * through a temp file in its system app, as before.
 */
export function useOpenMedia(
  session: AgentSessionKeyDto | null,
): (media: ChatMedia) => void {
  const openAttachment = useOpenAttachment();
  const openHeld = useContext(HeldMediaOpenerContext);
  const linked = useSessionExecution();
  return (media) => {
    if (!media.url && !linkedMediaCurrent(linked, session, media)) return;
    if (media.sessionAttachment) {
      if (media.sessionAttachment.openingEpoch !== getRootOpeningEpoch())
        return;
      const sourceProject = media.sessionAttachment.sessionFile?.projectPath;
      if (
        media.projectArtifact &&
        !linked &&
        !media.sessionAttachment.sessionFile?.lease &&
        media.path &&
        sourceProject &&
        isHostOwnedProject(sourceProject)
      ) {
        // Same-machine project media retains its artifact Peek, including
        // existing Git/owner actions. Its bytes are still issued by the Host.
        openAttachment?.(
          attachmentOf(
            media.path,
            media.name ?? undefined,
            "host",
            sourceProject,
          ),
        );
      } else if (
        !media.projectArtifact ||
        media.sessionAttachment.sessionFile?.lease
      ) {
        openAttachment?.(media.sessionAttachment);
      }
      return;
    }
    const project = session?.projectPath ?? getSpaceSnapshot().activeRootPath;
    if (
      media.path &&
      !media.data &&
      (isHostOwnedProject(project) || linked || session?.lease)
    ) {
      // Existing opaque/unsupported files are not media byte sources.
      // Keep same-machine artifact navigation through its normal opener,
      // not a raw local media retry.
      if (
        media.kind === "file" &&
        project &&
        !linked &&
        !session?.lease &&
        !isRemoteCopyKey(project)
      )
        openAttachment?.(
          attachmentOf(media.path, media.name ?? undefined, "host", project),
        );
      return;
    }
    if (
      media.path &&
      !isRemoteCopyKey(media.path) &&
      !isRemoteCopyKey(session?.sessionId) &&
      !linked &&
      !session?.lease &&
      !isHostOwnedProject(
        session?.projectPath ?? getSpaceSnapshot().activeRootPath,
      )
    ) {
      if (openAttachment) {
        openAttachment(attachmentOf(media.path, media.name ?? undefined));
      } else {
        void openInSystem(media.path);
      }
      return;
    }
    const held = heldMediaOf(session, media);
    if (held) {
      openHeld?.(held);
      return;
    }
    if (media.data && session) {
      openMediaData(session, media).catch(mediaOpenFailed);
    }
  };
}

type LinkedMediaSource = ReturnType<typeof useSessionExecution>;

function linkedMediaCurrent(
  linked: LinkedMediaSource,
  session: AgentSessionKeyDto | null,
  media: ChatMedia,
): boolean {
  if (!linked) return true;
  if (!linked.available || !linked.lease) return false;
  const intent = media.sessionAttachment?.sessionFile;
  return intent
    ? intent.lease === linked.lease &&
        intent.projectPath === linked.projectPath &&
        intent.expectedParticipant === linked.participantId
    : session?.lease === linked.lease &&
        (!session.projectPath || session.projectPath === linked.projectPath);
}

function canOpenObservedMedia(media: ChatMedia): boolean {
  const attachment = media.sessionAttachment;
  const intent = attachment?.sessionFile;
  return Boolean(
    intent &&
    attachment.openingEpoch === getRootOpeningEpoch() &&
    !isRemoteCopyKey(intent.projectPath) &&
    (attachment.hostNativeOpen || isHostOwnedProject(intent.projectPath)),
  );
}

/** External open is offered only for a native observation or existing device file. */
function canOpenMediaFileInApp(
  linked: LinkedMediaSource,
  session: AgentSessionKeyDto | null,
  media: ChatMedia,
): boolean {
  if (!linkedMediaCurrent(linked, session, media)) return false;
  if (media.sessionAttachment) return canOpenObservedMedia(media);
  return Boolean(
    media.path &&
    !isRemoteCopyKey(media.path) &&
    !isRemoteCopyKey(session?.sessionId) &&
    !linked &&
    !session?.lease &&
    !isHostOwnedProject(
      session?.projectPath ?? getSpaceSnapshot().activeRootPath,
    ),
  );
}

/** "Open in app" for a tile the window cannot show: exact file source or runtime-held data. */
export function useOpenMediaInApp(session: AgentSessionKeyDto | null) {
  const linked = useSessionExecution();
  const canOpenFile = (media: ChatMedia) =>
    canOpenMediaFileInApp(linked, session, media);
  const openInApp = (media: ChatMedia) => {
    if (!linkedMediaCurrent(linked, session, media)) return;
    if (media.sessionAttachment) {
      if (canOpenFile(media) && media.sessionAttachment.sessionFile) {
        void openObservedSessionFile(media.sessionAttachment.sessionFile).catch(
          mediaOpenFailed,
        );
      } else if (media.data && session)
        openMediaData(session, media).catch(mediaOpenFailed);
      return;
    }
    if (media.path && canOpenFile(media)) {
      void openInSystem(media.path);
    } else if (media.data && session) {
      openMediaData(session, media).catch(mediaOpenFailed);
    }
  };
  return { canOpenFile, openInApp };
}

/**
 * The media viewer's source of media the window holds (R2–R4): read on
 * open, freed on close; outside Svode only by its action.
 */
function heldMediaOf(
  session: AgentSessionKeyDto | null,
  media: ChatMedia,
): HeldMedia | null {
  if (media.kind === "file") return null;
  const { url, data } = media;
  const name = (mimeType: string | null) =>
    media.name ?? mediaFileName(media, mimeType ?? "");
  if (url) {
    const image = dataImage(url);
    return {
      key: media.key,
      name: name(image?.mimeType ?? media.mimeType),
      family: media.kind,
      load: async () => ({
        url,
        remote: !image,
        mimeType: image?.mimeType ?? media.mimeType,
        sizeBytes: image?.size ?? media.size,
      }),
      action: image
        ? {
            kind: "app",
            label: m.sessions_chat_media_open_in_app(),
            run: () => openDataImage(media, url),
          }
        : {
            kind: "browser",
            label: m.sessions_chat_media_open_in_browser(),
            run: () => openInSystem(url),
          },
    };
  }
  if (!data || !session) return null;
  return {
    key: media.key,
    name: name(media.mimeType),
    family: media.kind,
    load: async () => {
      const loaded = await loadMediaData(session, data);
      if (loaded.ok) {
        return {
          url: loaded.url,
          mimeType: loaded.mimeType,
          sizeBytes: loaded.size,
          release: loaded.release,
        };
      }
      const { outcome } = loaded;
      if (outcome.outcome === "error") {
        return {
          unavailable: m.sessions_chat_media_open_failed({
            message: outcome.message,
          }),
        };
      }
      return {
        unavailable:
          outcome.reason === "released"
            ? m.sessions_chat_media_released()
            : outcome.reason === "too_large"
              ? m.sessions_chat_media_too_large()
              : m.sessions_chat_media_not_provided(),
      };
    },
    action: {
      kind: "app",
      label: m.sessions_chat_media_open_in_app(),
      run: () => openMediaData(session, media),
    },
  };
}
