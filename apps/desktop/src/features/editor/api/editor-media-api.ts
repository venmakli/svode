import { openEmbeddedAssetExternal } from "@/platform/content-source/content-source-api";
import { portableAssetPath, portableDocumentPath } from "@/features/media";
import {
  getRootOpeningEpoch,
  getSpaceSnapshot,
  hasPendingRootEntry,
} from "@/features/space";
import {
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
} from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import {
  getActiveCopySession,
  isCurrentCopySession,
  isHostOwnedProject,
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

const WEB_URL = /^(https?:|data:|blob:)/i;
const UNPROVED_LOCAL_URL = /^(file:|asset:)/i;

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

/** Capture the opening before an editor callback can outlive its Page or
 * be invoked after the same physical project path is rebound. */
export function createEditorMediaOpener(
  context?: EditorAssetResolveContext | null,
): (url: string, stillCurrent?: boolean) => Promise<void> {
  const root = getSpaceSnapshot().activeRootPath;
  const epoch = getRootOpeningEpoch();
  const copySession = getActiveCopySession();
  const project = context?.projectPath ?? root;
  const hostOwned = isHostOwnedProject(project) || isHostOwnedProject(root);
  const explicitContext = resolveEditorAssetContext(context);
  const unavailable = () =>
    new RuntimeCapabilityUnavailableError(
      m.runtime_error_capability_unavailable(),
    );

  return async (url, stillCurrent = true) => {
    if (WEB_URL.test(url)) {
      await openPath(url);
      return;
    }
    if (
      !stillCurrent ||
      hasPendingRootEntry() ||
      getSpaceSnapshot().activeRootPath !== root ||
      getRootOpeningEpoch() !== epoch ||
      getActiveCopySession() !== copySession ||
      (isHostOwnedProject(project) || isHostOwnedProject(root)) !== hostOwned ||
      (context?.projectPath && context.projectPath !== root)
    ) {
      throw new RuntimeCopySupersededError(m.runtime_error_restarted());
    }
    // A file:/asset: string in a Page carries no device picker authority.
    // Unlike a portable asset path, it is not a registered source address.
    if (UNPROVED_LOCAL_URL.test(url)) {
      if (hostOwned) throw unavailable();
      await openPath(url);
      return;
    }
    if (!explicitContext) {
      if (hostOwned) throw unavailable();
      return;
    }
    if (isRemoteCopyKey(explicitContext.projectPath)) throw unavailable();
    const documentPath = portableDocumentPath(
      explicitContext.documentPath,
      explicitContext.spacePath,
    );
    const assetPath = portableAssetPath(
      url,
      explicitContext.projectPath,
      explicitContext.spacePath,
      documentPath,
    );
    if (!documentPath || !assetPath) throw unavailable();
    await openEmbeddedAssetExternal({
      projectPath: explicitContext.projectPath,
      spaceId:
        explicitContext.projectPath === explicitContext.spacePath
          ? null
          : explicitContext.sourceSpaceId,
      documentPath,
      assetPath,
    });
  };
}

export function openEditorMediaUrl(
  url: string,
  context?: EditorAssetResolveContext | null,
): Promise<void> {
  return createEditorMediaOpener(context)(url);
}
