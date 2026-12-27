import { spaceWatchReady } from "@/platform/runtime/signals";
import {
  invokeRuntime,
  RuntimeOutcomeUnknownError,
} from "@/platform/runtime/client";
import type { RepositoryAccessBlockerDto } from "@/platform/git/repository-access-api";
import type { UniqueIdDuplicateDto } from "@/platform/properties/properties-api";

export type PageCoverDto =
  | { type: "color"; value: string }
  | { type: "image"; path: string; position?: number | null };

export interface PageMetaDto {
  title: string;
  icon: string | null;
  description?: string | null;
  cover?: PageCoverDto | null;
  created: string;
  updated: string;
  extra: Record<string, unknown>;
}

export interface PageWarningDto {
  kind: string;
  message: string;
  path?: string | null;
  reason?: string | null;
  blockers?: RepositoryAccessBlockerDto[];
}

export interface PageNameConflictDto {
  parentPath: string | null;
  conflicts: Array<{ path: string; title: string }>;
}

export interface PageDto {
  meta: PageMetaDto;
  body: string;
  path: string;
  warnings?: PageWarningDto[];
  name_conflict?: PageNameConflictDto;
  /** Collection item reads only. */
  unique_id_duplicate?: UniqueIdDuplicateDto;
  source_version?: string | null;
}

export interface PageLinkValidationResultDto {
  url: string;
  exists: boolean;
}

export interface PageBacklinkDto {
  sourceSpaceId: string | null;
  sourcePath: string;
  linkCount: number;
}

export interface PageDetailStateDto {
  form: "leaf" | "folder" | "nestedCollection";
  subpageCount: number;
  otherFileCount: number;
}

export interface WritePageInputDto extends Record<string, unknown> {
  space: string;
  path: string;
  content: string;
  projectPath: string | null;
  sourceVersion: string;
}

export interface WritePageResultDto {
  write_nonce: string;
  source_version?: string | null;
}

export function createPage(input: {
  space: string;
  parentPath: string | null;
  title: string;
  contextualDefaults?: Record<string, unknown> | null;
  allocateUniqueTitle?: boolean;
  asReadme?: boolean;
  projectPath: string | null;
}): Promise<PageDto> {
  return invokeRuntime<PageDto>("create_page", { ...input });
}

export async function readPage(space: string, path: string): Promise<PageDto> {
  const ready = spaceWatchReady(space);
  if (ready) await ready;
  return invokeRuntime<PageDto>("read_page", { space, path });
}

export function getPageDetailState(input: {
  space: string;
  path: string;
}): Promise<PageDetailStateDto> {
  return invokeRuntime<PageDetailStateDto>("get_page_detail_state", {
    ...input,
  });
}

export function writePage(
  input: WritePageInputDto,
): Promise<WritePageResultDto> {
  return invokeRuntime<WritePageResultDto>("write_page_body", input, {
    owner: "body",
  });
}

/** Only the originally admitted write can ask for its version evidence. */
export async function confirmedBodyVersion(
  error: unknown,
): Promise<string | null> {
  if (!(error instanceof RuntimeOutcomeUnknownError) || !error.check)
    return null;
  const result = await error.check().catch(() => null);
  return result &&
    typeof result === "object" &&
    "source_version" in result &&
    typeof result.source_version === "string"
    ? result.source_version
    : null;
}

/** The Page an open session holds: body and metadata with unsaved edits. */
export interface RestorePageDto {
  body: string;
  meta: Pick<PageMetaDto, "title" | "icon" | "description" | "cover" | "extra">;
  /** Version of the source the session last read. */
  sourceVersion: string | null;
}

/**
 * Writes the Page at `path`, which must not exist, with the source a save of
 * `page` would leave; missing folders of the path are created. A taken path
 * is refused as `file_already_exists` naming the entry on disk.
 */
export function restorePageFile(input: {
  space: string;
  path: string;
  page: RestorePageDto;
  projectPath: string | null;
}): Promise<WritePageResultDto> {
  return invokeRuntime<WritePageResultDto>("restore_page_file", { ...input });
}

export function updatePageField(input: {
  space: string;
  filePath: string;
  field: string;
  value: unknown;
  projectPath: string | null;
}): Promise<PageDto> {
  return invokeRuntime<PageDto>("update_page_field", { ...input });
}

export function deletePage(input: {
  space: string;
  path: string;
  projectPath: string | null;
}): Promise<void> {
  return invokeRuntime<void>("delete_content", { ...input });
}

export function duplicatePage(input: {
  space: string;
  filePath: string;
  projectPath: string | null;
}): Promise<PageDto> {
  return invokeRuntime<PageDto>("duplicate_page", { ...input });
}

export function getPageBacklinks(input: {
  space: string;
  targetPath: string;
  projectPath: string | null;
}): Promise<PageBacklinkDto[]> {
  return invokeRuntime<PageBacklinkDto[]>("get_backlinks", { ...input });
}

export function convertPageToFolder(input: {
  space: string;
  filePath: string;
  projectPath: string | null;
}): Promise<PageDto> {
  return invokeRuntime<PageDto>("convert_page_to_folder", { ...input });
}

export function convertPageToLeaf(input: {
  space: string;
  filePath: string;
  projectPath: string | null;
}): Promise<PageDto> {
  return invokeRuntime<PageDto>("convert_page_to_leaf", { ...input });
}

export function validatePageLinks(input: {
  space: string;
  path: string;
  projectPath: string | null;
}): Promise<PageLinkValidationResultDto[]> {
  return invokeRuntime<PageLinkValidationResultDto[]>("validate_links", input);
}
