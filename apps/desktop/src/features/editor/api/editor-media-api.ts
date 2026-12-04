import { openEmbeddedAssetExternal } from "@/platform/content-source/content-source-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  filesToFileList,
  managedSourcePathForFile,
  pickManagedMediaFiles,
} from "@/platform/filesystem/native-file-picker";
import { openPath } from "@/platform/native/shell";
import type { MediaKind } from "@/platform/upload/media-types";
import {
  importManagedAttachment,
  type ManagedImportResultDto,
} from "@/platform/attachments/attachments-api";

import type { EditorAssetResolveContext } from "../lib/editor-asset-context";
import { resolveEditorAssetContext } from "../lib/editor-asset-context";

const EXTERNAL = /^(https?:|data:|blob:|asset:|file:)/i;

export { filesToFileList };
export type { ManagedImportResultDto };

export function pickEditorMediaFiles(kind: MediaKind): Promise<File[]> {
  return pickManagedMediaFiles(kind);
}

export function sourcePathForEditorMediaFile(file: File): string | null {
  return managedSourcePathForFile(file);
}

export function importEditorMediaAsset(
  input: Parameters<typeof importManagedAttachment>[0],
): Promise<ManagedImportResultDto> {
  return importManagedAttachment(input);
}

export async function openEditorMediaUrl(
  url: string,
  context?: EditorAssetResolveContext | null,
) {
  const explicitContext = resolveEditorAssetContext(context);
  if (
    isRemoteCopyKey(explicitContext?.projectPath) &&
    /^(file:|asset:)/i.test(url)
  )
    return;
  if (EXTERNAL.test(url)) {
    await openPath(url);
    return;
  }

  if (!explicitContext) return;

  if (isRemoteCopyKey(explicitContext.projectPath)) return;
  const root =
    explicitContext.spacePath.replaceAll("\\", "/").replace(/\/$/, "") + "/";
  const full = explicitContext.documentAbsPath.replaceAll("\\", "/");
  if (!full.startsWith(root)) return;
  await openEmbeddedAssetExternal({
    projectPath: explicitContext.projectPath,
    spaceId:
      explicitContext.projectPath === explicitContext.spacePath
        ? null
        : explicitContext.sourceSpaceId,
    documentPath: full.slice(root.length),
    assetPath: url,
  });
}
