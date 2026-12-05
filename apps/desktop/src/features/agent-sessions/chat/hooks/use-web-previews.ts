import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useEffect, useMemo, useState } from "react";
import { htmlDocumentApp } from "@/features/document";
import { normalizeGitStatusPath, useGitStore } from "@/features/git";
import { getRootOpeningEpoch, useSpace } from "@/features/space";
import { sessionHtmlPreview } from "@/platform/content-source/content-source-api";
import {
  observedAttachment,
  requiresSessionSource,
  type SessionFileOrigin,
} from "./use-session-file";
import { attachmentExists } from "../api/attachments";
import { locateAttachment, type Attachment } from "../model/attachments";
import type { ChangedFile, TurnChanges } from "../model/changed-files";
import {
  WEB_PREVIEW_LIMIT,
  webPreviewCandidates,
  webPreviewFiles,
} from "../model/web-previews";

export interface WebPreview {
  file: ChangedFile;
  /** The file is gone: its card does nothing. */
  removed: boolean;
  attachment?: Attachment;
}

interface Resolved {
  key: string;
  appFiles: ReadonlySet<string>;
  removed: ReadonlySet<string>;
}

/**
 * The «Веб-превью» cards of a finished turn (Stage 11 `06` H1), once it is
 * known which candidates are files of an App of the project and which are
 * gone. Empty until then. A file saved, restored or deleted in a Space
 * changes its Git status, which checks the cards again; a moved file found
 * gone then leaves the cards.
 */
export function useWebPreviews(changes: TurnChanges | null): WebPreview[] {
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const spaces = useSpace((state) => state.spaces);
  const activeRootId = useSpace((state) => state.activeRootId);
  const projectPath = rootSpaces.find(
    (space) => space.id === activeRootId,
  )?.path;
  const known = useMemo(() => [...rootSpaces, ...spaces], [rootSpaces, spaces]);
  const candidates = webPreviewCandidates(changes, known).filter(
    (file) => !isRemoteCopyKey(file.path),
  );
  const key = candidates.map((file) => file.path).join("\n");

  // The Git state of each candidate in the project; "" outside or clean.
  // As a string, a status change elsewhere does not render the turn again.
  const statusKey = useGitStore((state) =>
    key
      .split("\n")
      .map((path) => {
        const location = locateAttachment(path, known);
        if (!location) return "";
        const relative = normalizeGitStatusPath(location.path);
        return (
          state.statuses[location.spacePath]?.files.find(
            (file) => normalizeGitStatusPath(file.path) === relative,
          )?.state ?? ""
        );
      })
      .join("\n"),
  );

  const [resolved, setResolved] = useState<Resolved | null>(null);
  useEffect(() => {
    if (!key) return;
    let cancelled = false;
    void Promise.all(
      key.split("\n").map(async (path) => {
        const location = locateAttachment(path, known);
        const [app, exists] = await Promise.all([
          location
            ? htmlDocumentApp({
                projectPath: projectPath ?? location.spacePath,
                spaceId:
                  location.spaceId === activeRootId ? null : location.spaceId,
                path: location.path,
              }).catch(() => null)
            : null,
          attachmentExists(path).catch(() => false),
        ]);
        return { path, app: app !== null, exists };
      }),
    ).then((facts) => {
      if (cancelled) return;
      setResolved({
        key,
        appFiles: new Set(
          facts.filter((fact) => fact.app).map((fact) => fact.path),
        ),
        removed: new Set(
          facts.filter((fact) => !fact.exists).map((fact) => fact.path),
        ),
      });
    });
    return () => {
      cancelled = true;
    };
    // A changed Git state of a candidate may mean it is gone or back.
  }, [activeRootId, key, known, projectPath, statusKey]);

  if (!key || resolved?.key !== key) return [];
  return webPreviewFiles(candidates, resolved.appFiles, resolved.removed).map(
    (file) => ({
      file,
      removed: resolved.removed.has(file.path),
    }),
  );
}

/** Session rows must not inspect an active artifact path. The source host
 * classifies only exactly observed HTML; no viewport or raw bytes are issued
 * until the user opens a card. */
export function useSessionWebPreviews(
  changes: TurnChanges | null,
  origin: SessionFileOrigin | null,
): WebPreview[] {
  const candidates = origin
    ? (changes?.files ?? [])
        .filter(
          (file) =>
            file.change !== "deleted" &&
            /\.html?$/iu.test(file.name) &&
            file.fileObservation &&
            requiresSessionSource(origin, file.path),
        )
        .map((file) => ({
          file,
          attachment: observedAttachment(
            origin,
            file.fileObservation!.itemId,
            { kind: "tool_location", path: file.fileObservation!.path },
            file.path,
            file.name,
          ),
        }))
    : [];
  const key = JSON.stringify(
    candidates.map((candidate) => [
      candidate.file.path,
      candidate.file.change,
      candidate.attachment.sessionFile,
      candidate.attachment.openingEpoch,
    ]),
  );
  const [resolved, setResolved] = useState<{
    key: string;
    paths: string[];
  } | null>(null);
  useEffect(() => {
    if (!origin || key === "[]") return;
    let disposed = false;
    void (async () => {
      const paths: string[] = [];
      for (const candidate of candidates) {
        if (
          disposed ||
          getRootOpeningEpoch() !== origin.openingEpoch ||
          paths.length >= WEB_PREVIEW_LIMIT
        )
          break;
        if (
          await sessionHtmlPreview(candidate.attachment.sessionFile!).catch(
            () => false,
          )
        )
          paths.push(candidate.file.path);
      }
      if (!disposed && getRootOpeningEpoch() === origin.openingEpoch)
        setResolved({ key, paths });
    })();
    return () => {
      disposed = true;
    };
    // The exact observation/participant/lease/opening signature owns this read.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);
  if (resolved?.key !== key) return [];
  return candidates
    .filter((candidate) => resolved.paths.includes(candidate.file.path))
    .map((candidate) => ({ ...candidate, removed: false }));
}
