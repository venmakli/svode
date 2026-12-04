import { openEmbeddedAssetExternal } from "@/platform/content-source/content-source-api";
import {
  isCurrentCopySession,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import {
  filesToFileList,
  managedSourcePathForFile,
  pickManagedMediaFiles,
} from "@/platform/filesystem/native-file-picker";
import { readWebViewDroppedFilePaths } from "@/platform/native/file-drop";
import { openPath } from "@/platform/native/shell";
import type { MediaKind } from "@/platform/upload/media-types";
import {
  importManagedAttachment,
  requireManagedImportCapability,
  type ManagedImportResultDto,
} from "@/platform/attachments/attachments-api";

import type {
  EditorAssetResolveContext,
  ResolvedEditorDocumentContext,
} from "../lib/editor-asset-context";
import {
  createEditorImportIntent,
  rememberEditorImportFiles,
  type EditorImportIntent,
} from "../lib/editor-import-intent";
import { resolveEditorAssetContext } from "../lib/editor-asset-context";

const EXTERNAL = /^(https?:|data:|blob:|asset:|file:)/i;

export { filesToFileList };
export type { ManagedImportResultDto };

export async function pickEditorMediaFiles(
  kind: MediaKind,
  context: ResolvedEditorDocumentContext | null = null,
  stillCurrent?: () => boolean,
  onDetached?: (files: File[], intent: EditorImportIntent) => Promise<void>,
): Promise<File[]> {
  if (!context) return [];
  const intent = createEditorImportIntent(context);
  await requireManagedImportCapability(context.projectPath);
  // Flush the original Page before the picker can outlive its selection.
  await context.prepareManagedImport?.();
  intent.prepared = true;
  const files = await pickManagedMediaFiles(kind);
  rememberEditorImportFiles(files, intent);
  if (
    files.length &&
    (stillCurrent?.() === false || !isCurrentCopySession(intent.copySession))
  ) {
    await onDetached?.(files, intent);
    return [];
  }
  return files;
}

export async function sourcePathForEditorMediaFile(
  file: File,
): Promise<string | null> {
  const picked = managedSourcePathForFile(file);
  if (picked) return picked;
  const [dropped] = await readWebViewDroppedFilePaths([file]);
  return dropped ?? null;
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
