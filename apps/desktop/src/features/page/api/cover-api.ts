import { pickMediaFilePaths } from "@/platform/filesystem/native-file-picker";
import {
  importManagedAttachment,
  captureManagedImportCopy,
  type ManagedImportResultDto,
} from "@/platform/attachments/attachments-api";

import { isCurrentCopySession } from "@/platform/runtime/copy-address";
import {
  issueContentSource,
  revokeContentSource,
} from "@/platform/content-source/content-source-api";
import { enqueuePageFieldSave } from "../lib/page-field-save-queue";
import type { Page, PageCover } from "../model/types";
import { readPage, updatePageField } from "./page-api";

export interface CoverImportTarget {
  projectPath: string;
  spaceId: string | null;
  contentPath: string;
  copySession?: number;
}

export function uploadCoverImage(
  target: CoverImportTarget,
  sourcePath: string,
  signal: AbortSignal,
): Promise<ManagedImportResultDto> {
  return importManagedAttachment({ ...target, sourcePath, signal });
}

export async function pickCoverImageFile(): Promise<string | null> {
  const [path] = await pickMediaFilePaths("image", false);
  return path ?? null;
}

/** After the original renderer retired, keep the destination exact and run the
 * existing field operation in its normal queue, not a later surface's writer.
 * A new copy admission is never an automatic continuation: explicit Retry
 * verifies the still-published original attachment and current Page metadata. */
export async function completeDetachedCoverMetadata(input: {
  projectPath: string;
  spacePath: string;
  spaceId: string | null;
  page: Page;
  result: ManagedImportResultDto;
  copySession: number | undefined;
  explicitRetry: boolean;
  isOriginalProjectAvailable: () => boolean;
}): Promise<void> {
  const {
    projectPath,
    spacePath,
    spaceId,
    page,
    result,
    copySession,
    explicitRetry,
    isOriginalProjectAvailable,
  } = input;
  const key = `${spacePath}:${result.contentPath}`;
  await enqueuePageFieldSave(key, async () => {
    if (
      !isOriginalProjectAvailable() ||
      (!explicitRetry && !isCurrentCopySession(copySession))
    )
      throw new Error("Original Page copy is unavailable");
    const verificationSession = captureManagedImportCopy(projectPath);
    const verifyCurrent = () => {
      if (
        !isOriginalProjectAvailable() ||
        !isCurrentCopySession(verificationSession)
      )
        throw new Error("Original Page copy changed during recovery");
    };
    const current = await readPage({ spacePath, path: result.contentPath });
    verifyCurrent();
    if (current.path !== result.contentPath)
      throw new Error("Original Page path changed");
    const intended: PageCover = {
      type: "image",
      path: result.coverPath,
      position: 50,
    };
    if (sameCover(current.meta.cover, intended)) return;
    if (!sameCover(current.meta.cover, page.meta.cover))
      throw new Error("Original Page cover has changed");
    // A Space/Collection README need not be an Attachments view owner.
    // Verify the exact existing image through the shared source owner instead
    // of reconstructing an owner path or widening attachment-list authority.
    const image = await issueContentSource<{ sizeBytes: number }>(
      {
        projectPath,
        spaceId,
        targetPath: result.coverPath,
      },
      "image",
    );
    try {
      verifyCurrent();
      if (
        image.sourceSpacePath !== spacePath ||
        image.sourcePath !== result.attachmentPath ||
        image.sizeBytes !== result.sizeBytes
      )
        throw new Error("Original imported image is no longer present");
    } finally {
      await revokeContentSource(image).catch(() => undefined);
    }
    verifyCurrent();
    await updatePageField({
      projectPath,
      spacePath,
      filePath: result.contentPath,
      field: "cover",
      value: intended,
    });
  });
}

function sameCover(
  a: PageCover | null | undefined,
  b: PageCover | null | undefined,
): boolean {
  if (!a || !b) return !a && !b;
  if (a.type === "color" && b.type === "color") return a.value === b.value;
  if (a.type === "image" && b.type === "image")
    return a.path === b.path && (a.position ?? 50) === (b.position ?? 50);
  return false;
}
