import { useEffect, useState } from "react";
import {
  issueContentSource,
  contentSourceUrl,
  revokeContentSource,
  validateContentSource,
} from "@/platform/content-source/content-source-api";
import {
  createAssetPlaybackSource,
  revokeMediaSource,
} from "@/platform/media/media-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listenScopedSignal } from "@/platform/runtime/signals";

export interface AssetSourceInput {
  projectPath: string | null;
  spacePath: string | null;
  spaceId: string | null;
  assetPath: string | undefined;
  documentPath?: string | null;
  allowLocalPlayback?: boolean;
}
const external = /^(https?:|data:|blob:)/i;
/** A capability lives only while this exact consumer/asset is mounted. */
export function useAssetSourceUrl({
  projectPath,
  spacePath,
  spaceId,
  assetPath,
  documentPath,
  allowLocalPlayback = false,
}: AssetSourceInput): string | undefined {
  const [source, setSource] = useState<{ key: string; url: string } | null>(
    null,
  );
  const key = JSON.stringify([
    projectPath,
    spacePath,
    spaceId,
    assetPath,
    documentPath,
  ]);
  useEffect(() => {
    if (
      !projectPath ||
      !spacePath ||
      (projectPath !== spacePath && !spaceId) ||
      !assetPath ||
      external.test(assetPath)
    )
      return;
    let closed = false;
    let revision = 0;
    let current:
      | {
          url: string;
          release: () => Promise<void>;
          validate: () => Promise<void>;
          spacePath: string;
          sourcePath?: string;
          settle: () => void;
        }
      | undefined;
    let unlisten: (() => void) | undefined;
    let checking: typeof current;
    const release = () => {
      if (current) {
        current.settle();
        void current.release().catch(() => undefined);
        current = undefined;
      }
    };
    const load = async () => {
      const ticket = ++revision;
      try {
        const doc = portableDocumentPath(documentPath, spacePath);
        if (documentPath && !doc) return;
        const target = portableAssetPath(
          assetPath,
          projectPath,
          spacePath,
          doc,
        );
        if (!target) return;
        const address = {
          projectPath,
          spaceId: projectPath === spacePath ? null : spaceId,
          targetPath: target,
        };
        const options = doc ? { documentPath: doc } : {};
        let handle: NonNullable<typeof current>;
        if (
          allowLocalPlayback &&
          !isRemoteCopyKey(projectPath) &&
          playback.test(target)
        ) {
          const playbackSource = await createAssetPlaybackSource({
            ...address,
            ...options,
          });
          handle = {
            url: playbackSource.sourceUrl,
            spacePath,
            settle: () => {},
            release: () => revokeMediaSource(playbackSource.capabilityToken),
            validate: async () => {
              throw new Error("Playback source invalidated");
            },
          };
        } else {
          const source = await issueContentSource(address, "asset", options);
          handle = {
            url: contentSourceUrl(source),
            spacePath: source.sourceSpacePath ?? spacePath,
            sourcePath: source.sourcePath,
            settle: () => {},
            release: () => revokeContentSource(source),
            validate: () => validateContentSource(source),
          };
        }
        if (closed || ticket !== revision) {
          await handle.release().catch(() => undefined);
          return;
        }
        release();
        current = handle;
        if (handle.spacePath !== spacePath) {
          const stop = await listenScopedSignal(
            { kind: "space", project: projectPath, space: handle.spacePath },
            onInvalidate,
          );
          if (closed || current !== handle) {
            stop();
            return;
          }
          handle.settle = stop;
        }
        setSource({ key, url: handle.url });
      } catch {
        if (!closed && ticket === revision) setSource(null);
      }
    };
    const onInvalidate = (
      signal: Parameters<Parameters<typeof listenScopedSignal>[1]>[0],
    ) => {
      const targetSpace = current?.spacePath ?? spacePath;
      if (signal.name === "runtime:refresh") {
        if (signal.payload.projectPath !== projectPath) return;
      } else if (signal.name === "attachments:invalidated") {
        if (
          signal.payload.projectPath !== projectPath ||
          signal.payload.spacePath !== targetSpace ||
          (current?.sourcePath &&
            !signal.payload.changes.some(
              (change) =>
                change.path === current?.sourcePath ||
                change.kind === "boundary",
            ))
        )
          return;
      } else if (signal.name === "space:assets_changed") {
        if (
          signal.payload.projectPath !== projectPath ||
          signal.payload.space !== targetSpace
        )
          return;
      } else return;
      if (!current) {
        void load();
        return;
      }
      const checked = current;
      if (checking === checked) return;
      checking = checked;
      void checked
        .validate()
        .catch(() => {
          if (!closed && checked === current) {
            release();
            setSource(null);
            void load();
          }
        })
        .finally(() => {
          if (checking === checked) checking = undefined;
        });
    };
    void (async () => {
      const stop = await listenScopedSignal(
        { kind: "space", project: projectPath, space: spacePath },
        onInvalidate,
      );
      if (closed) {
        stop();
        return;
      }
      unlisten = stop;
      await load();
    })().catch(() => {
      if (!closed) setSource(null);
    });
    return () => {
      closed = true;
      unlisten?.();
      release();
    };
  }, [
    projectPath,
    spacePath,
    spaceId,
    assetPath,
    documentPath,
    allowLocalPlayback,
    key,
  ]);
  if (assetPath && external.test(assetPath)) return assetPath;
  return source?.key === key ? source.url : undefined;
}

const playback =
  /\.(mp3|wav|m4a|aac|flac|ogg|opus|mp4|m4v|mov|webm|mkv|avi|wmv|mpg|mpeg|3gp|wma|aiff)$/i;
function portableDocumentPath(
  path: string | null | undefined,
  space: string,
): string | undefined {
  if (!path) return undefined;
  const normalized = path.replaceAll("\\", "/");
  if (!normalized.startsWith("/") && !/^[a-z]:\//i.test(normalized))
    return normalized;
  const base = space.replaceAll("\\", "/").replace(/\/$/, "") + "/";
  return normalized.startsWith(base)
    ? normalized.slice(base.length)
    : undefined;
}
function portableAssetPath(
  path: string,
  project: string,
  space: string,
  doc?: string,
): string | undefined {
  const normalized = path.replaceAll("\\", "/");
  if (!normalized.startsWith("/") && !/^[a-z]:\//i.test(normalized))
    return normalized;
  if (isRemoteCopyKey(project)) return undefined;
  const root = project.replaceAll("\\", "/").replace(/\/$/, "") + "/";
  if (!normalized.startsWith(root)) return undefined;
  const from = [
    ...space.replaceAll("\\", "/").split("/").filter(Boolean),
    ...(doc?.split("/").slice(0, -1) ?? []),
  ];
  const to = normalized.split("/").filter(Boolean);
  let common = 0;
  while (
    common < from.length &&
    common < to.length &&
    from[common] === to[common]
  )
    common++;
  return [...Array(from.length - common).fill(".."), ...to.slice(common)].join(
    "/",
  );
}
