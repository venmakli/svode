import {
  useCallback,
  useLayoutEffect,
  useRef,
  useSyncExternalStore,
  type MouseEvent,
} from "react";
import { toast } from "sonner";
import {
  attachmentImportRefusalMessage,
  runCancellableAttachmentImport,
} from "@/features/attachments/import-refusal";
import {
  confirmRuntimeCreation,
  RuntimeCreationUnconfirmed,
} from "@/features/runtime-connection/recovery";
import {
  captureManagedImportCopy,
  requireManagedImportCapability,
  type ManagedImportResultDto,
} from "@/platform/attachments/attachments-api";
import { RuntimeCreationNeedsCheck } from "@/platform/runtime/client";
import { isCurrentCopySession } from "@/platform/runtime/copy-address";
import * as m from "@/paraglide/messages.js";
import { pickCoverImageFile, uploadCoverImage } from "../api/cover-api";
import type { Page } from "../model/types";
import {
  coverImportOwnerKey,
  pendingCoverImports,
  reserveCoverImport,
  subscribePendingCoverImports,
} from "../model/cover-import-pending";

interface CoverOwner {
  projectPath: string;
  spacePath: string;
  spaceId: string | null;
  page: Page;
}
interface CoverImportOptions {
  owner: CoverOwner | null;
  prepare(): Promise<boolean>;
  currentFieldPath(): string | undefined;
  /** Adopt the confirmed path and use the Page's current metadata session. */
  apply(result: ManagedImportResultDto): Promise<void>;
  /** The original Page's metadata-only continuation after its surface left. */
  applyDetached(
    owner: CoverOwner,
    result: ManagedImportResultDto,
    copySession: number | undefined,
    explicitRetry: boolean,
  ): Promise<void>;
  writeFailureShown(error: unknown): boolean;
}
const identity = (owner: CoverOwner | null) =>
  owner &&
  JSON.stringify([
    owner.projectPath,
    owner.spacePath,
    owner.spaceId,
    owner.page.path,
  ]);

/** The picker, publication and metadata write are distinct stages. A retry
 * of the metadata stage only receives the already-confirmed import result. */
export function useCoverUpload(options: CoverImportOptions) {
  const latest = useRef(options);
  const mounted = useRef(true);
  const generation = useRef(0);
  const key = identity(options.owner);
  const busyKeys = useSyncExternalStore(
    subscribePendingCoverImports,
    pendingCoverImports,
    pendingCoverImports,
  );
  const ownerKey = options.owner ? coverImportOwnerKey(options.owner) : null;
  useLayoutEffect(() => {
    if (identity(latest.current.owner) !== key) generation.current++;
    latest.current = options;
  }, [key, options]);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const upload = useCallback(async () => {
    const origin = options.owner;
    if (!origin) return;
    const finish = reserveCoverImport(coverImportOwnerKey(origin));
    if (!finish) return;
    const copySession = captureManagedImportCopy(origin.projectPath);
    const admittedGeneration = generation.current;
    const isOriginal = (canonical?: string) => {
      const visible = latest.current.owner;
      if (
        !mounted.current ||
        !visible ||
        !isCurrentCopySession(copySession) ||
        visible.projectPath !== origin.projectPath ||
        visible.spacePath !== origin.spacePath ||
        visible.spaceId !== origin.spaceId
      )
        return false;
      if (
        generation.current === admittedGeneration &&
        visible.page.path === origin.page.path
      )
        return true;
      return (
        generation.current === admittedGeneration + 1 &&
        canonical !== undefined &&
        canonical !== origin.page.path &&
        visible.page.path === canonical
      );
    };
    const showMetadataRetry = (result: ManagedImportResultDto) => {
      // The binary already exists. A retry continues only the metadata
      // write on the original saved copy, never reopens the picker.
      let retrying = false;
      const retry = async () => {
        if (retrying) return;
        retrying = true;
        try {
          await options.applyDetached(origin, result, copySession, true);
          toast.success(m.page_cover_import_confirmed(), { id: notice });
        } catch {
          show();
        } finally {
          retrying = false;
        }
      };
      const settings = {
        duration: Infinity,
        action: {
          label: m.page_surface_save_retry(),
          onClick: (event: MouseEvent<HTMLButtonElement>) => {
            event.preventDefault();
            void retry();
          },
        },
      };
      const show = () =>
        toast.warning(m.page_cover_import_metadata_pending(), {
          ...settings,
          id: notice,
        });
      const notice = toast.warning(
        m.page_cover_import_metadata_pending(),
        settings,
      );
    };
    const applyConfirmed = async (result: ManagedImportResultDto) => {
      if (isOriginal(result.contentPath)) {
        const active = latest.current;
        try {
          await active.apply(result);
        } catch (error) {
          // Prefer the Page-owned failed metadata draft. If adoption failed
          // before recording it, retain a metadata-only recovery action.
          if (
            !isOriginal(result.contentPath) ||
            !active.writeFailureShown(error)
          )
            showMetadataRetry(result);
          throw new RuntimeCreationUnconfirmed(m.page_save_error_cover(), {
            cause: error,
          });
        }
        return;
      }
      try {
        await options.applyDetached(origin, result, copySession, false);
      } catch (error) {
        showMetadataRetry(result);
        throw new RuntimeCreationUnconfirmed(m.page_save_error_cover(), {
          cause: error,
        });
      }
    };
    let awaitingCheck = false;
    try {
      await requireManagedImportCapability(origin.projectPath);
      if (!isOriginal()) {
        toast.warning(m.page_cover_import_owner_changed());
        return;
      }
      if (!(await options.prepare())) return;
      const stillAtPreparedPath = () =>
        options.currentFieldPath() === origin.page.path;
      if (!isOriginal() || !stillAtPreparedPath()) {
        toast.warning(m.page_cover_import_owner_changed());
        return;
      }
      const sourcePath = await pickCoverImageFile();
      if (!sourcePath) return;
      // The picker may have outlived a newer draft. Only an original
      // still-visible Page may flush again; the captured owner never changes.
      if (isOriginal() && !(await latest.current.prepare())) return;
      // A successful pending title write has its authoritative alias even
      // before React commits the new route. Never import into the retired path.
      if (!stillAtPreparedPath()) {
        toast.warning(m.page_cover_import_owner_changed());
        return;
      }
      const result = await confirmRuntimeCreation(
        runCancellableAttachmentImport((signal) =>
          uploadCoverImage(
            {
              projectPath: origin.projectPath,
              spaceId: origin.spaceId,
              contentPath: origin.page.path,
              copySession,
            },
            sourcePath,
            signal,
          ),
        ),
        {
          checking: m.attachments_import_checking(),
          confirmed: m.page_cover_import_confirmed(),
          refused: attachmentImportRefusalMessage,
          afterLateConfirmation: applyConfirmed,
          onLateSettled: finish,
        },
      );
      await applyConfirmed(result);
    } catch (error) {
      if (error instanceof RuntimeCreationUnconfirmed) {
        awaitingCheck = error.cause instanceof RuntimeCreationNeedsCheck;
      } else toast.error(attachmentImportRefusalMessage(error));
    } finally {
      if (!awaitingCheck) finish();
    }
  }, [options]);
  return {
    upload,
    available: ownerKey !== null,
    busy: ownerKey !== null && busyKeys.has(ownerKey),
  };
}
