import * as React from "react";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import {
  attachmentImportRefusalMessage,
  AttachmentImportUnconfirmed,
} from "@/features/attachments/import-refusal";
import { publishEditorImportFile } from "../hooks/publish-editor-import-file";

import {
  MediaAdapterProvider,
  type MediaAdapter,
} from "@/components/ui/media-adapter";

import {
  createEditorMediaOpener,
  filesToFileList,
  openEditorMediaUrl,
  pickEditorMediaFiles,
} from "../api/editor-media-api";
import {
  EditorAssetResolveProvider,
  useResolvedAssetUrl,
  useResolvedAssetPlayback,
  useResolvedEditorDocumentContext,
} from "../hooks/use-resolved-asset-url";
import type { EditorAssetResolveContext } from "../lib/editor-asset-context";
import { getErrorMessage, useUploadFile } from "../hooks/use-upload-file";

const editorMediaAdapter: MediaAdapter = {
  filesToFileList,
  getErrorMessage,
  openUrl: (url) => openEditorMediaUrl(url),
  pickFiles: async () => [],
  useResolvedUrl: useResolvedAssetUrl,
  useResolvedPlayback: useResolvedAssetPlayback,
  useUploadFile,
};

export function EditorMediaAdapterProvider({
  children,
  documentPath,
  projectPath,
  spaceId,
  spacePath,
  prepareManagedImport,
  onDocumentPathChange,
}: {
  children: React.ReactNode;
  documentPath: string | null;
  projectPath: string | null;
  spaceId: string | null;
  spacePath: string | null;
  prepareManagedImport: () => Promise<void>;
  onDocumentPathChange: (path: string) => void;
}) {
  const context = React.useMemo<EditorAssetResolveContext>(
    () => ({
      documentPath,
      projectPath,
      spaceId,
      spacePath,
      prepareManagedImport,
      onDocumentPathChange,
    }),
    [
      documentPath,
      onDocumentPathChange,
      prepareManagedImport,
      projectPath,
      spaceId,
      spacePath,
    ],
  );
  const importContext = useResolvedEditorDocumentContext(context);
  const currentImportContext = React.useRef(importContext);
  const currentOpenContext = React.useRef(context);
  const documentKey = JSON.stringify([
    importContext?.projectPath,
    importContext?.sourceSpaceId,
    importContext?.documentPath,
  ]);
  const generation = React.useRef({ key: documentKey, value: 0 });
  const mounted = React.useRef(true);
  React.useLayoutEffect(() => {
    currentImportContext.current = importContext;
    currentOpenContext.current = context;
    if (generation.current.key !== documentKey)
      generation.current = {
        key: documentKey,
        value: generation.current.value + 1,
      };
  }, [importContext, documentKey, context]);
  React.useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const adapter = React.useMemo<MediaAdapter>(() => {
    const openUrl = createEditorMediaOpener(context);
    return {
      ...editorMediaAdapter,
      openUrl: (url) =>
        openUrl(url, mounted.current && currentOpenContext.current === context),
      pickFiles: (kind, stillCurrent) => {
        const admitted = generation.current.value;
        return pickEditorMediaFiles(
          kind,
          importContext,
          () => {
            const visible = currentImportContext.current;
            return (
              mounted.current &&
              generation.current.value === admitted &&
              stillCurrent?.() !== false &&
              visible?.projectPath === importContext?.projectPath &&
              visible?.sourceSpaceId === importContext?.sourceSpaceId &&
              visible?.documentPath === importContext?.documentPath
            );
          },
          async (files, intent) => {
            // The original picker is still a real import intent. Publish to
            // that captured owner without inserting into a later editor.
            try {
              for (const file of files)
                await publishEditorImportFile(file, intent);
              toast.success(m.attachments_import_confirmed());
            } catch (error) {
              if (!(error instanceof AttachmentImportUnconfirmed))
                toast.error(attachmentImportRefusalMessage(error));
            }
          },
        );
      },
    };
  }, [context, importContext]);

  return (
    <EditorAssetResolveProvider value={context}>
      <MediaAdapterProvider adapter={adapter}>{children}</MediaAdapterProvider>
    </EditorAssetResolveProvider>
  );
}
