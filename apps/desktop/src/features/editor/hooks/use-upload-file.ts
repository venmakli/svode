import * as React from "react";

import { toast } from "sonner";

import {
  attachmentImportRefusalMessage,
  AttachmentImportUnconfirmed,
} from "@/features/attachments/import-refusal";
import { isCurrentCopySession } from "@/platform/runtime/copy-address";
import type { ManagedImportResultDto } from "../api/editor-media-api";

import { useEditorDocumentContext } from "./use-resolved-asset-url";
import { editorImportIntentFor } from "../lib/editor-import-intent";
import { publishEditorImportFile } from "./publish-editor-import-file";

/**
 * Shape returned by `useUploadFile` — matches the subset of Plate's
 * `UploadedFile` contract that the media node components consume. The `url`
 * is the markdown link path the editor stores in the node: relative to the
 * source document after the backend has finalized the colocated file.
 */
export interface UploadedFile {
  key: string;
  url: string;
  name: string;
  size: number;
  type: string;
}

interface UseUploadFileProps {
  onUploadComplete?: (file: UploadedFile) => void;
  onUploadError?: (error: unknown) => void;
}

/**
 * Tauri-backed upload hook. It passes the native source path to the managed
 * import service and returns the markdown link only after disk finalization.
 * The editor resolves that link to a scoped filesystem URL at render time.
 */
export function useUploadFile({
  onUploadComplete,
  onUploadError,
}: UseUploadFileProps = {}) {
  const editorDocument = useEditorDocumentContext();
  const currentDocument = React.useRef(editorDocument);
  const documentKey = JSON.stringify([
    editorDocument?.projectPath,
    editorDocument?.sourceSpaceId,
    editorDocument?.documentPath,
  ]);
  const generation = React.useRef({ key: documentKey, value: 0 });
  const mounted = React.useRef(true);
  React.useLayoutEffect(() => {
    currentDocument.current = editorDocument;
    if (generation.current.key !== documentKey)
      generation.current = {
        key: documentKey,
        value: generation.current.value + 1,
      };
  }, [editorDocument, documentKey]);
  React.useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const [uploadedFile, setUploadedFile] = React.useState<UploadedFile>();
  const [uploadingFile, setUploadingFile] = React.useState<File>();
  const [progress, setProgress] = React.useState<number>(0);
  const [isUploading, setIsUploading] = React.useState(false);

  async function uploadFile(file: File): Promise<UploadedFile | undefined> {
    // Snapshot the editor-local document at upload initiation. If the user
    // switches the app selection while the native import is running, the asset still
    // belongs to the document where the upload was started.
    if (!editorDocument) {
      const err = new Error("No active document");
      toast.error(err.message);
      onUploadError?.(err);
      return undefined;
    }
    const intent = editorImportIntentFor(file, editorDocument);
    const uiContext = editorDocument;
    const uiGeneration = generation.current.value;
    const uploadContext = intent.context;
    const { projectPath, sourceSpaceId } = uploadContext;
    setIsUploading(true);
    setUploadingFile(file);
    setProgress(0);

    let addressedPath = intent.contentPath;
    function handoff(result: ManagedImportResultDto): UploadedFile | undefined {
      const visible = currentDocument.current;
      const sameSession =
        generation.current.value === uiGeneration ||
        (generation.current.value === uiGeneration + 1 &&
          visible?.documentPath === result.contentPath &&
          result.contentPath !== uiContext.documentPath);
      const stillOriginal =
        mounted.current &&
        sameSession &&
        isCurrentCopySession(intent.copySession) &&
        visible?.projectPath === projectPath &&
        visible.sourceSpaceId === sourceSpaceId &&
        (visible.documentPath === uploadContext.documentPath ||
          visible.documentPath === addressedPath ||
          visible.documentPath === result.contentPath);
      // The original accepted operation can finish after selection or
      // unmount. Its bytes are still valid, but the retired editor is not.
      if (!stillOriginal) return undefined;
      if (result.contentPath !== visible.documentPath)
        uiContext.onDocumentPathChange?.(result.contentPath);
      const uploaded: UploadedFile = {
        key: result.attachmentPath,
        url: result.markdownUrl,
        name: result.fileName,
        size: result.sizeBytes,
        type: result.mime,
      };
      setUploadedFile(uploaded);
      onUploadComplete?.(uploaded);
      return uploaded;
    }

    try {
      const result = await publishEditorImportFile(file, intent, {
        onStart: (contentPath) => {
          addressedPath = contentPath;
          if (mounted.current) setProgress(25);
        },
        afterLateConfirmation: async (confirmed) => {
          handoff(confirmed);
        },
      });
      if (mounted.current) setProgress(100);
      return handoff(result);
    } catch (error) {
      if (!(error instanceof AttachmentImportUnconfirmed)) {
        toast.error(attachmentImportRefusalMessage(error));
        if (mounted.current) onUploadError?.(error);
      }
      return undefined;
    } finally {
      if (mounted.current) {
        setProgress(0);
        setIsUploading(false);
        setUploadingFile(undefined);
      }
    }
  }

  return {
    isUploading,
    progress,
    uploadedFile,
    uploadFile,
    uploadingFile,
  };
}

export function getErrorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  if (err && typeof err === "object" && "message" in err) {
    const msg = (err as { message: unknown }).message;
    if (typeof msg === "string") return msg;
  }
  return "Upload failed";
}

export function showErrorToast(err: unknown) {
  toast.error(getErrorMessage(err));
}
