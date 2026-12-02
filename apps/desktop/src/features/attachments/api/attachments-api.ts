import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import {
  importManagedAttachment,
  listAttachments as listAttachmentsDto,
  listenAttachmentOwnerLifecycle,
  listenAttachmentsInvalidated,
  type AttachmentOwnerLifecycleEventDto,
  type AttachmentsSnapshotDto,
  type ManagedImportResultDto,
} from "@/platform/attachments/attachments-api";
import type { UnlistenFn } from "@/platform/native/events";
import { pickMediaFilePaths } from "@/platform/filesystem/native-file-picker";

import type { AttachmentOwnerInput, AttachmentsSnapshot } from "../model/types";

export async function getAttachmentsSnapshot(
  owner: AttachmentOwnerInput,
): Promise<AttachmentsSnapshot> {
  return snapshotFromDto(await listAttachmentsDto(owner));
}

export async function pickAttachmentImportSource(): Promise<string | null> {
  const [sourcePath] = await pickMediaFilePaths("file", false);
  return sourcePath ?? null;
}

export function importAttachmentFile(
  input: Parameters<typeof importManagedAttachment>[0],
): Promise<ManagedImportResultDto> {
  return importManagedAttachment(input);
}

export function subscribeAttachmentsInvalidated(
  owner: { projectPath: string; spacePath: string },
  handler: Parameters<typeof listenAttachmentsInvalidated>[1],
): Promise<UnlistenFn> {
  return listenAttachmentsInvalidated(owner, handler);
}

export function subscribeAttachmentOwnerLifecycle(
  projectPath: string,
  handler: (event: AttachmentOwnerLifecycleEventDto) => void,
): Promise<UnlistenFn> {
  return listenAttachmentOwnerLifecycle(projectPath, handler);
}

export type { AttachmentOwnerLifecycleEventDto };

function snapshotFromDto(dto: AttachmentsSnapshotDto): AttachmentsSnapshot {
  return {
    diagnostics: dto.diagnostics,
    generation: dto.generation,
    owner: dto.owner,
    items: dto.items.map((item) => ({ ...item })),
  };
}

export function subscribeAttachmentRefresh(
  spacePath: string,
  handler: () => void,
): Promise<UnlistenFn> {
  return listenRuntimeSpaceRefresh(spacePath, handler);
}
