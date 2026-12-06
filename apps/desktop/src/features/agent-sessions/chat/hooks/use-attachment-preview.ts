import { useEffect, useState, useSyncExternalStore } from "react";
import { getRootOpeningEpoch, getSpaceSnapshot, useSpace } from "@/features/space";
import { getActiveCopySession, isHostOwnedProject } from "@/platform/runtime/copy-address";
import {
  attachmentExists,
  localPathKind,
  readImagePreview,
  readPagePreview,
  type LocalPathKind,
  type PagePreview,
} from "../api/attachments";
import {
  attachmentKind,
  locateAttachment,
  type Attachment,
} from "../model/attachments";

/**
 * Badges check their files again when the window comes back, e.g. after a
 * file was deleted in the file manager, and when a send found one gone.
 */
let availabilityCheck = 0;
const availabilityListeners = new Set<() => void>();

/** Checks again whether the files of all badges are still there. */
export function recheckAttachments() {
  availabilityCheck += 1;
  for (const listener of availabilityListeners) listener();
}

function subscribeAvailabilityCheck(listener: () => void) {
  availabilityListeners.add(listener);
  if (availabilityListeners.size === 1) {
    window.addEventListener("focus", recheckAttachments);
  }
  return () => {
    availabilityListeners.delete(listener);
    if (availabilityListeners.size === 0) {
      window.removeEventListener("focus", recheckAttachments);
    }
  };
}

/** Whether the file is still there; null until first checked. */
export function useAttachmentAvailable(path: string, source?: Attachment["source"], sourceProject?: string): boolean | null {
  const projectPath = useSpace((state) => state.activeRootPath);
  const key = JSON.stringify([path, source, sourceProject, projectPath, getRootOpeningEpoch()]);
  const check = useSyncExternalStore(
    subscribeAvailabilityCheck,
    () => availabilityCheck,
  );
  const [state, setState] = useState<{ key: string; available: boolean } | null>(
    null,
  );
  useEffect(() => {
    let cancelled = false;
    if (source === "retained" || source === "session") return;
    attachmentExists(path, source === "device", sourceProject)
      .then((available) => {
        if (!cancelled) setState({ key, available });
      })
      .catch(() => {
        if (!cancelled) setState({ key, available: false });
      });
    return () => {
      cancelled = true;
    };
  }, [key, path, check, source, sourceProject]);
  return source === "retained" || source === "session" ? true : state?.key === key ? state.available : null;
}

/**
 * What a path in agent text names: a file, a folder, or nothing (null);
 * undefined until first checked. Checked again with the badges.
 */
export function useLocalPathKind(
  path: string | null,
): LocalPathKind | null | undefined {
  const check = useSyncExternalStore(
    subscribeAvailabilityCheck,
    () => availabilityCheck,
  );
  const projectPath = useSpace((state) => state.activeRootPath);
  const openingEpoch = getRootOpeningEpoch();
  const copySession = getActiveCopySession();
  const hostOwned = isHostOwnedProject(projectPath);
  const key = JSON.stringify([path, projectPath, openingEpoch, copySession, hostOwned]);
  const [state, setState] = useState<{
    key: string;
    kind: LocalPathKind | null;
  } | null>(null);
  useEffect(() => {
    if (
      !path ||
      getSpaceSnapshot().activeRootPath !== projectPath ||
      getRootOpeningEpoch() !== openingEpoch ||
      getActiveCopySession() !== copySession ||
      isHostOwnedProject(projectPath) !== hostOwned
    ) return;
    let cancelled = false;
    localPathKind(path)
      .then((kind) => {
        if (!cancelled) setState({ key, kind });
      })
      .catch(() => {
        if (!cancelled) setState({ key, kind: null });
      });
    return () => {
      cancelled = true;
    };
  }, [path, check, key, projectPath, openingEpoch, copySession, hostOwned]);
  if (!path) return null;
  return state?.key === key ? state.kind : undefined;
}

export type AttachmentPreview =
  | { state: "loading" }
  | { state: "image"; url: string }
  | { state: "page"; page: PagePreview }
  /** Nothing beyond name, path and type. */
  | { state: "plain" };

/** What the preview card shows, loaded while the card is open. */
export function useAttachmentPreview(
  attachment: Attachment,
  open: boolean,
): AttachmentPreview {
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const spaces = useSpace((state) => state.spaces);
  const projectPath = useSpace((state) => state.activeRootPath);
  const key = JSON.stringify([attachment.path, attachment.source, attachment.sourceProject, projectPath, getRootOpeningEpoch()]);
  const kind = attachmentKind(attachment.source === "retained" ? attachment.name : attachment.path);
  const location =
    kind === "page"
      ? locateAttachment(attachment.path, [...rootSpaces, ...spaces])
      : null;
  const spacePath = location?.spacePath ?? null;
  const pagePath = location?.path ?? null;
  const [preview, setPreview] = useState<{
    key: string;
    value: AttachmentPreview;
  } | null>(null);

  useEffect(() => {
    if (!open || attachment.source === "retained" || attachment.source === "session") return;
    const path = attachment.path;
    if (attachment.sourceProject && attachment.sourceProject !== projectPath) return;
    let cancelled = false;
    let url: string | null = null;
    const settle = (value: AttachmentPreview) => {
      if (!cancelled) setPreview({ key, value });
    };
    if (kind === "image") {
      readImagePreview(path, attachment.source === "device", attachment.sourceProject)
        .then((blob) => {
          if (cancelled) return;
          if (!blob) return settle({ state: "plain" });
          url = URL.createObjectURL(blob);
          settle({ state: "image", url });
        })
        .catch(() => settle({ state: "plain" }));
    } else if (spacePath && pagePath) {
      readPagePreview(spacePath, pagePath)
        .then((page) => settle({ state: "page", page }))
        .catch(() => settle({ state: "plain" }));
    } else {
      settle({ state: "plain" });
    }
    return () => {
      cancelled = true;
      if (url) URL.revokeObjectURL(url);
    };
  }, [key, attachment.path, attachment.source, attachment.sourceProject, projectPath, kind, open, pagePath, spacePath]);

  if (attachment.source === "retained" || attachment.source === "session" ||
      (attachment.sourceProject && attachment.sourceProject !== projectPath)) return { state: "plain" };
  return preview?.key === key ? preview.value : { state: "loading" };
}
