import { invokeCommand } from "@/platform/native/invoke";
import {
  listenProjectSpacesChanged,
  listenSpaceSynced,
} from "@/platform/space/space-events-api";
import type { UnlistenFn } from "@/platform/native/events";
import {
  captureManagedImportCopy,
  invokeManagedAttachment,
  invokeRuntime,
} from "@/platform/runtime/client";
import {
  isHostOwnedProject,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import {
  readProjectConnection,
  type ProjectConnectionStatus,
} from "@/platform/runtime/connection";
import * as m from "@/paraglide/messages.js";
import { MAX_MATERIALIZED_DROP_BYTES } from "@/platform/native/file-drop";
import {
  listenScopedSignal,
  spaceWatchReady,
  type AttachmentsInvalidationSignal,
} from "@/platform/runtime/signals";

export type AttachmentKindDto =
  | "page"
  | "collection"
  | "app"
  | "directory"
  | "document"
  | "media";
export type AttachmentAvailabilityDto =
  | "available"
  | "limited"
  | "external_only";

export interface AttachmentItemDto {
  key: string;
  path: string;
  sourceShape: "file" | "directory";
  contentPath: string | null;
  ownerPath: string | null;
  sourcePath: string;
  hasApp: boolean;
  hasChildren?: boolean;
  icon: string | null;
  kind: AttachmentKindDto;
  format: string;
  availability: AttachmentAvailabilityDto;
  displayName: string;
  modified: string;
  sizeBytes: number | null;
}

export interface AttachmentsSnapshotDto {
  owner: {
    projectPath: string;
    spaceId: string | null;
    spacePath: string;
    ownerPath: string;
    repositoryPath: string;
  };
  generation: string;
  items: AttachmentItemDto[];
  diagnostics: Array<{ code: string; path: string }>;
}

export type AttachmentOwnerLifecycleEventDto =
  | {
      kind: "synced";
      projectPath: string;
      spaceId: string | null;
    }
  | {
      kind: "registered" | "removed";
      projectPath: string;
      spaceId: string;
    }
  | {
      kind: "status_changed";
      projectPath: string;
      spaceId: string;
      oldStatus: "ready" | "missing" | "broken";
      newStatus: "ready" | "missing" | "broken";
    };

export function listAttachments(input: {
  branchPath?: string;
  projectPath: string;
  spaceId: string | null;
  ownerPath: string;
}): Promise<AttachmentsSnapshotDto> {
  return invokeRuntime<AttachmentsSnapshotDto>("attachments_list", input);
}

export interface ManagedImportSourceInfoDto {
  name: string;
  sizeBytes: number;
  mime: string;
}

export interface ManagedImportResultDto {
  contentPath: string;
  attachmentPath: string;
  markdownUrl: string;
  coverPath: string;
  fileName: string;
  mime: string;
  sizeBytes: number;
  changedPaths: string[];
}

export function inspectManagedImportSource(
  sourcePath: string,
): Promise<ManagedImportSourceInfoDto> {
  return invokeCommand<ManagedImportSourceInfoDto>(
    "attachments_inspect_import_source",
    { sourcePath },
  );
}

type ManagedImportDestination = {
  projectPath: string;
  spaceId: string | null;
  contentPath: string;
  /** Captured before the picker or virtual-file intake opens. */
  copySession?: number;
  signal?: AbortSignal;
};
export { captureManagedImportCopy };
export type ManagedImportInput = ManagedImportDestination &
  (
    | { sourcePath: string; fileName?: string | null; file?: never }
    | { file: File; sourcePath?: never; fileName?: never }
  );

/** Capability and connection refusal for a project classified as host-owned. */
export function managedImportUnavailableReason(
  projectPath: string,
  status: ProjectConnectionStatus | null,
): string | undefined {
  const online = status && ["connected", "restarted"].includes(status.phase);
  if (online && status?.capabilities?.includes("attachment_import"))
    return undefined;
  if (isRemoteCopyKey(projectPath))
    return m.runtime_error_remote_surface_unavailable();
  return online
    ? m.runtime_error_capability_unavailable()
    : m.runtime_error_connection_unavailable();
}

export async function requireManagedImportCapability(
  projectPath: string,
): Promise<void> {
  if (!isHostOwnedProject(projectPath)) return;
  const reason = managedImportUnavailableReason(
    projectPath,
    await readProjectConnection(projectPath),
  );
  if (reason) throw new Error(reason);
}

export async function importManagedAttachment(
  input: ManagedImportInput,
): Promise<ManagedImportResultDto> {
  const { copySession, signal, ...request } = input;
  await requireManagedImportCapability(request.projectPath);
  if (request.file) {
    const { file, ...destination } = request;
    if (file.size > MAX_MATERIALIZED_DROP_BYTES)
      throw new Error("Dropped virtual files exceed the 100 MiB limit");
    const bytes = new Uint8Array(await file.arrayBuffer());
    if (bytes.byteLength > MAX_MATERIALIZED_DROP_BYTES)
      throw new Error("Dropped virtual files exceed the 100 MiB limit");
    return await invokeManagedAttachment<ManagedImportResultDto>(
      { ...destination, fileName: file.name },
      bytes,
      copySession,
      signal,
    );
  }
  return await invokeManagedAttachment<ManagedImportResultDto>(
    { ...request },
    undefined,
    copySession,
    signal,
  );
}

export async function listenAttachmentsInvalidated(
  owner: { projectPath: string; spacePath: string },
  handler: (payload: AttachmentsInvalidationSignal) => void,
): Promise<UnlistenFn> {
  const unlisten = await listenScopedSignal(
    { kind: "space", project: owner.projectPath, space: owner.spacePath },
    (signal) => {
      if (signal.name === "attachments:invalidated") {
        handler(signal.payload);
      }
    },
  );
  await spaceWatchReady(owner.spacePath);
  return unlisten;
}

export async function listenAttachmentOwnerLifecycle(
  projectPath: string,
  handler: (payload: AttachmentOwnerLifecycleEventDto) => void,
): Promise<UnlistenFn> {
  const stopSync = await listenSpaceSynced(projectPath, (payload) =>
    handler({ kind: "synced", ...payload }),
  );
  try {
    const stopMembership = await listenProjectSpacesChanged(
      projectPath,
      (signal) => {
        switch (signal.name) {
          case "space:added":
            handler({ kind: "registered", ...signal.payload });
            break;
          case "space:removed":
            handler({ kind: "removed", ...signal.payload });
            break;
          case "space:status_changed":
            handler({ kind: "status_changed", ...signal.payload });
            break;
        }
      },
    );
    return () => {
      stopMembership();
      stopSync();
    };
  } catch (error) {
    stopSync();
    throw error;
  }
}
