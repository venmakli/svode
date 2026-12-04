import { useEffect, useState } from "react";
import {
  issueContentSource,
  contentSourceUrl,
  revokeContentSource,
  validateContentSource,
} from "@/platform/content-source/content-source-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listenScopedSignal } from "@/platform/runtime/signals";
import { mediaFailureFromNative } from "../api/media-api";
import { classifyPlaybackFailure } from "../model/playback-failure";
import {
  mediaFamilyFromFormat,
  mediaFormatFromPath,
  type MediaFailure,
} from "../model/types";

export interface AssetSourceInput {
  projectPath: string | null;
  spacePath: string | null;
  spaceId: string | null;
  assetPath: string | undefined;
  documentPath?: string | null;
  allowPlayback?: boolean;
}
const external = /^(https?:|data:|blob:)/i;
interface AssetSourceResolution {
  url?: string;
  failure?: MediaFailure;
  onError?: (code?: number, metadataLoaded?: boolean) => void;
}
export function useAssetSourceUrl(input: AssetSourceInput): string | undefined {
  return useAssetSource(input).url;
}

/** A capability lives only while this exact consumer/asset is mounted. */
export function useAssetSource({
  projectPath,
  spacePath,
  spaceId,
  assetPath,
  documentPath,
  allowPlayback = false,
}: AssetSourceInput): AssetSourceResolution {
  const [source, setSource] = useState<
    ({ key: string } & AssetSourceResolution) | null
  >(null);
  const key = JSON.stringify([
    projectPath,
    spacePath,
    spaceId,
    assetPath,
    documentPath,
    allowPlayback,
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
        if (documentPath && !doc) {
          setSource({ key, failure: { kind: "source_missing" } });
          return;
        }
        const target = portableAssetPath(
          assetPath,
          projectPath,
          spacePath,
          doc,
        );
        if (!target) {
          setSource({ key, failure: { kind: "source_missing" } });
          return;
        }
        const address = {
          projectPath,
          spaceId: projectPath === spacePath ? null : spaceId,
          targetPath: target,
        };
        const options = doc ? { documentPath: doc } : {};
        const format = mediaFormatFromPath(target);
        const isPlayback =
          allowPlayback &&
          format !== null &&
          mediaFamilyFromFormat(format) !== "image";
        const source = await issueContentSource<{
          requiresRangeRequests?: boolean;
        }>(address, isPlayback ? "playback_asset" : "asset", options);
        const handle: NonNullable<typeof current> = {
          url: contentSourceUrl(source),
          spacePath: source.sourceSpacePath ?? spacePath,
          sourcePath: source.sourcePath,
          settle: () => {},
          release: () => revokeContentSource(source),
          validate: () => validateContentSource(source),
        };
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
        setSource({
          key,
          url: handle.url,
          onError: allowPlayback
            ? (code = 0, metadataLoaded = false) => {
                // The native player reports either a decoder error or a
                // failed read. Recheck the issued source first, and never
                // let an old player's event settle a later asset.
                if (closed || current !== handle) return;
                void handle
                  .validate()
                  .then(
                    () =>
                      classifyPlaybackFailure(
                        code,
                        metadataLoaded,
                        source.requiresRangeRequests ?? false,
                      ),
                    mediaFailureFromNative,
                  )
                  .then((failure) => {
                    if (!closed && current === handle) {
                      release();
                      setSource({ key, failure });
                    }
                  });
              }
            : undefined,
        });
      } catch (error) {
        if (!closed && ticket === revision) {
          release();
          setSource({ key, failure: mediaFailureFromNative(error) });
        }
      }
    };
    const onInvalidate = (
      signal: Parameters<Parameters<typeof listenScopedSignal>[1]>[0],
    ) => {
      const targetSpace = current?.spacePath ?? spacePath;
      if (signal.name === "runtime:refresh") {
        if (signal.payload.projectPath !== projectPath) return;
        // An old token is never revived on reattachment.
        release();
        setSource(null);
        void load();
        return;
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
    })().catch((error) => {
      if (!closed) setSource({ key, failure: mediaFailureFromNative(error) });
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
    allowPlayback,
    key,
  ]);
  if (assetPath && external.test(assetPath)) return { url: assetPath };
  return source?.key === key ? source : {};
}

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
