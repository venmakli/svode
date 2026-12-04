import {
  confirmAttachmentImport,
  runCancellableAttachmentImport,
} from "@/features/attachments/import-refusal";
import {
  importEditorMediaAsset,
  sourcePathForEditorMediaFile,
  type ManagedImportResultDto,
} from "../api/editor-media-api";
import {
  runEditorImport,
  type EditorImportIntent,
} from "../lib/editor-import-intent";

/** One workflow for a mounted placeholder and an original picker whose
 * renderer retired before selection. Only the caller may hand off the UI. */
export function publishEditorImportFile(
  file: File,
  intent: EditorImportIntent,
  options: {
    onStart?(path: string): void;
    afterLateConfirmation?(result: ManagedImportResultDto): Promise<void>;
  } = {},
): Promise<ManagedImportResultDto> {
  return runEditorImport(intent, async (contentPath) => {
    options.onStart?.(contentPath);
    const sourcePath = await sourcePathForEditorMediaFile(file);
    const destination = {
      projectPath: intent.context.projectPath,
      spaceId: intent.context.sourceSpaceId,
      contentPath,
      copySession: intent.copySession,
    };
    return confirmAttachmentImport(
      runCancellableAttachmentImport((signal) =>
        importEditorMediaAsset(
          sourcePath
            ? { ...destination, sourcePath, fileName: file.name, signal }
            : { ...destination, file, signal },
        ),
      ),
      async (confirmed) => {
        intent.contentPath = confirmed.contentPath;
        await options.afterLateConfirmation?.(confirmed);
      },
    );
  });
}
