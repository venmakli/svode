import { invokeCommand } from "@/platform/native/invoke";
import { listenProjectSpacesChanged } from "@/platform/space/space-events-api";
import { listen, type UnlistenFn } from "@/platform/native/events";
import { invokeRuntime } from "@/platform/runtime/client";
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

export function importManagedAttachment(input: {
  projectPath: string;
  spaceId: string | null;
  contentPath: string;
  sourcePath: string;
  fileName?: string | null;
}): Promise<ManagedImportResultDto> {
  return invokeCommand<ManagedImportResultDto>("attachments_import_file", {
    ...input,
  });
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
  const stopSync = await listen<{
    projectPath: string;
    spaceId?: string | null;
  }>("space:synced", (event) =>
    handler({
      kind: "synced",
      projectPath: event.payload.projectPath,
      spaceId: event.payload.spaceId ?? null,
    }),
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
