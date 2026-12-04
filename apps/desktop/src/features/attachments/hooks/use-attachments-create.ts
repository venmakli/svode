import { captureManagedImportCopy } from "@/platform/attachments/attachments-api";
import { useCallback, useLayoutEffect, useMemo, useRef } from "react";
import { isCurrentCopySession } from "@/platform/runtime/copy-address";

import type { CollectionCreateCapability } from "@/features/collection";
import { publishPageFilenameWarnings } from "@/features/page";
import { createPage } from "@/features/page/page-api";
import { useOpenPage } from "@/features/page/navigation";
import { usePageSurfaceSession } from "@/features/page/scope-surface";
import { useSpaceTreeSync } from "@/features/space";
import * as m from "@/paraglide/messages.js";

import {
  importAttachmentFile,
  pickAttachmentImportSource,
} from "../api/attachments-api";
import { createAttachmentsCreateCapability } from "../model/create";
import {
  attachmentImportRefusalMessage,
  confirmAttachmentImport,
  runCancellableAttachmentImport,
  AttachmentImportUnconfirmed,
} from "../import-refusal";
import type { AttachmentOwnerRef } from "../model/types";

export function useAttachmentsCreate({
  owner,
  readOnly,
  importUnavailableReason,
  refresh,
}: {
  owner: AttachmentOwnerRef;
  readOnly: boolean;
  importUnavailableReason?: string;
  refresh(): Promise<void>;
}): CollectionCreateCapability {
  const currentOwner = useRef(owner);
  useLayoutEffect(() => {
    currentOwner.current = owner;
  }, [owner]);
  const mounted = useRef(true);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const openPage = useOpenPage();
  const pageSurface = usePageSurfaceSession();
  const reloadTreePathParent = useSpaceTreeSync(
    (state) => state.reloadTreePathParent,
  );
  const createOwnerPage = useCallback(
    () =>
      pageSurface.runMutation(async () => {
        const page = await createPage({
          allocateUniqueTitle: true,
          parentPath:
            owner.identityKind === "page-directory" ? owner.ownerPath : null,
          projectPath: owner.projectPath,
          spacePath: owner.spacePath,
          title: String(m.editor_untitled()),
        });
        publishPageFilenameWarnings(page.warnings);
        await reloadTreePathParent(owner.spaceId, page.path);
        openPage(page.path, owner.spaceId);
      }),
    [openPage, owner, pageSurface, reloadTreePathParent],
  );

  const importOwnerFile = useCallback(async () => {
    if (importUnavailableReason) return;
    const copySession = captureManagedImportCopy(owner.projectPath);
    let sourcePath: string | null = null;
    let imported = false;
    const refreshOriginal = async () => {
      if (
        mounted.current &&
        currentOwner.current.ownerKey === owner.ownerKey &&
        currentOwner.current.projectPath === owner.projectPath &&
        isCurrentCopySession(copySession)
      )
        await refresh();
    };
    try {
      // The original owner and its writes are captured before the picker.
      await pageSurface.runMutation(async () => {
        sourcePath ??= await pickAttachmentImportSource();
        if (!sourcePath) return;
        await confirmAttachmentImport(
          runCancellableAttachmentImport((signal) =>
            importAttachmentFile({
              contentPath: owner.contentPath,
              projectPath: owner.projectPath,
              sourcePath: sourcePath!,
              copySession,
              signal,
              spaceId:
                owner.projectPath === owner.spacePath ? null : owner.spaceId,
            }),
          ),
          refreshOriginal,
        );
        imported = true;
        await refreshOriginal();
      });
    } catch (error) {
      if (error instanceof AttachmentImportUnconfirmed) return;
      if (imported) throw error;
      throw new Error(attachmentImportRefusalMessage(error), { cause: error });
    }
  }, [owner, pageSurface, refresh, importUnavailableReason]);

  return useMemo(
    () =>
      createAttachmentsCreateCapability({
        hasDirectCollection: owner.hasDirectCollection,
        onCreatePage: createOwnerPage,
        onImportFile: importOwnerFile,
        ...(importUnavailableReason && !readOnly
          ? {
              importState: {
                status: "disabled",
                reason: importUnavailableReason,
              },
            }
          : {}),
        state: readOnly
          ? { reason: m.attachments_read_only(), status: "disabled" }
          : { status: "idle" },
      }),
    [
      createOwnerPage,
      importOwnerFile,
      owner.hasDirectCollection,
      readOnly,
      importUnavailableReason,
    ],
  );
}
