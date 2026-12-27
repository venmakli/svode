import {
  createPage as createPageDto,
  convertPageToFolder as convertPageToFolderDto,
  convertPageToLeaf as convertPageToLeafDto,
  deletePage as deletePageDto,
  duplicatePage as duplicatePageDto,
  getPageDetailState as getPageDetailStateDto,
  type PageLinkValidationResultDto,
  readPage as readPageDto,
  restorePageFile as restorePageFileDto,
  updatePageField as updatePageFieldDto,
  validatePageLinks as validatePageLinksDto,
  writePage as writePageDto,
  type PageDto,
  type WritePageResultDto,
} from "@/platform/pages/pages-api";
import {
  createContentTreeFolder,
  saveContentTreeOrder,
} from "@/platform/space/content-tree-api";
import { convertToCollection as convertToCollectionDto } from "@/platform/collections/collections-api";
import { normalizePage } from "../model/normalize-page";
import { trackOwnContentDeletion } from "../model/own-path-change";
import type {
  Page,
  PageDetailState,
  PageLinkValidationResult,
  WritePageResult,
} from "../model/types";
import { normalizePagePath } from "../lib/path";
import { confirmPageCreation } from "../lib/creation-outcome";

export { confirmedBodyVersion } from "@/platform/pages/pages-api";

export interface ReadPageInput {
  spacePath: string;
  path: string;
}

export interface CreatePageInput {
  spacePath: string;
  parentPath: string | null;
  title: string;
  contextualDefaults?: Record<string, unknown> | null;
  allocateUniqueTitle?: boolean;
  asReadme?: boolean;
  projectPath?: string | null;
}

export interface UpdatePageFieldInput {
  spacePath: string;
  filePath: string;
  field: string;
  value: unknown;
  projectPath: string | null;
}

export interface WritePageInput {
  spacePath: string;
  path: string;
  content: string;
  projectPath: string | null;
  /** Version of the source this body was edited from. */
  sourceVersion: string;
}

export interface ValidatePageLinksInput {
  spacePath: string;
  path: string;
  projectPath: string | null;
}

export interface DeletePageInput {
  spacePath: string;
  path: string;
  projectPath?: string | null;
}

export interface DuplicatePageInput {
  spacePath: string;
  filePath: string;
  projectPath?: string | null;
}

export interface ConvertPageToFolderInput {
  spacePath: string;
  filePath: string;
  projectPath?: string | null;
}

export interface ConvertPageToLeafInput {
  spacePath: string;
  filePath: string;
  projectPath?: string | null;
}

export interface ConvertPageToNestedCollectionInput {
  spacePath: string;
  filePath: string;
  projectPath?: string | null;
}

export interface CreatePageFolderInput {
  spacePath: string;
  /** The folder of a folder-form Page. */
  parentPath: string;
  name: string;
  projectPath?: string | null;
}

export interface GetPageDetailStateInput {
  spacePath: string;
  path: string;
}

export interface SavePageTreeOrderInput {
  spacePath: string;
  orderKey: string;
  pages: Page[];
  projectPath?: string | null;
}

export interface SavePageTreeOrderNamesInput {
  spacePath: string;
  orderKey: string;
  names: string[];
  projectPath?: string | null;
}

export async function readPage(input: ReadPageInput): Promise<Page> {
  const page = await readPageDto(input.spacePath, input.path);
  return pageFromDto(page);
}

export function getPageDetailState(
  input: GetPageDetailStateInput,
): Promise<PageDetailState> {
  return getPageDetailStateDto({
    space: input.spacePath,
    path: input.path,
  });
}

export async function createPage(input: CreatePageInput): Promise<Page> {
  const page = await confirmPageCreation(
    createPageDto({
      space: input.spacePath,
      parentPath: input.parentPath,
      title: input.title,
      contextualDefaults: input.contextualDefaults ?? null,
      allocateUniqueTitle: input.allocateUniqueTitle ?? false,
      asReadme: input.asReadme ?? false,
      projectPath: input.projectPath ?? null,
    }),
  );
  return pageFromDto(page);
}

export async function updatePageField(
  input: UpdatePageFieldInput,
): Promise<Page> {
  const page = await updatePageFieldDto({
    space: input.spacePath,
    filePath: input.filePath,
    field: input.field,
    value: input.value,
    projectPath: input.projectPath,
  });
  return pageFromDto(page);
}

export async function writePage(
  input: WritePageInput,
): Promise<WritePageResult> {
  const result = await writePageDto({
    space: input.spacePath,
    path: input.path,
    content: input.content,
    projectPath: input.projectPath,
    sourceVersion: input.sourceVersion,
  });
  return writeResultFromDto(result);
}

export interface RestorePageFileInput {
  spacePath: string;
  /** The Page as its session holds it; its path no longer exists. */
  page: Page;
  projectPath: string | null;
}

/**
 * Writes the Page file again at the path it disappeared from, with the
 * source a save of its body and metadata would leave.
 */
export async function restorePageFile(
  input: RestorePageFileInput,
): Promise<WritePageResult> {
  const { meta } = input.page;
  const result = await restorePageFileDto({
    space: input.spacePath,
    path: input.page.path,
    page: {
      body: input.page.body,
      meta: {
        title: meta.title,
        icon: meta.icon,
        description: meta.description ?? null,
        cover: meta.cover ?? null,
        extra: meta.extra,
      },
      sourceVersion: input.page.source_version ?? null,
    },
    projectPath: input.projectPath,
  });
  return writeResultFromDto(result);
}

export async function validatePageLinks(
  input: ValidatePageLinksInput,
): Promise<PageLinkValidationResult[]> {
  const result = await validatePageLinksDto({
    space: input.spacePath,
    path: input.path,
    projectPath: input.projectPath,
  });
  return result.map(linkValidationResultFromDto);
}

export function deletePage(input: DeletePageInput): Promise<void> {
  return trackOwnContentDeletion(input, () =>
    deletePageDto({
      space: input.spacePath,
      path: input.path,
      projectPath: input.projectPath ?? null,
    }),
  );
}

export async function duplicatePage(input: DuplicatePageInput): Promise<Page> {
  const page = await duplicatePageDto({
    space: input.spacePath,
    filePath: input.filePath,
    projectPath: input.projectPath ?? null,
  });
  return pageFromDto(page);
}

export async function convertPageToFolder(
  input: ConvertPageToFolderInput,
): Promise<Page> {
  const page = await convertPageToFolderDto({
    space: input.spacePath,
    filePath: input.filePath,
    projectPath: input.projectPath ?? null,
  });
  return pageFromDto(page);
}

export async function convertPageToLeaf(
  input: ConvertPageToLeafInput,
): Promise<Page> {
  const page = await convertPageToLeafDto({
    space: input.spacePath,
    filePath: input.filePath,
    projectPath: input.projectPath ?? null,
  });
  return pageFromDto(page);
}

/** Creates a folder inside a folder-form Page; returns the folder path. */
export function createPageFolder(
  input: CreatePageFolderInput,
): Promise<string> {
  return createContentTreeFolder({
    space: input.spacePath,
    parentPath: input.parentPath,
    name: input.name,
    projectPath: input.projectPath ?? null,
  });
}

export async function convertPageToNestedCollection(
  input: ConvertPageToNestedCollectionInput,
): Promise<Page> {
  const conversion = await convertToCollectionDto({
    spacePath: input.spacePath,
    path: input.filePath,
    projectPath: input.projectPath ?? null,
  });
  return pageFromDto(conversion.page);
}

export async function savePageTreeOrder({
  spacePath,
  orderKey,
  pages,
  projectPath,
}: SavePageTreeOrderInput) {
  await savePageTreeOrderNames({
    spacePath,
    orderKey,
    names: pages.map(orderNameForPage),
    projectPath,
  });
}

export async function savePageTreeOrderNames({
  spacePath,
  orderKey,
  names,
  projectPath,
}: SavePageTreeOrderNamesInput) {
  await saveContentTreeOrder({
    space: spacePath,
    sections: { [orderKey || "."]: names },
    projectPath: projectPath ?? null,
  });
}

function pageFromDto(page: PageDto): Page {
  return normalizePage(page);
}

function orderNameForPage(page: Page) {
  const path = normalizePagePath(page.path);
  if (path.toLowerCase().endsWith("/readme.md")) {
    const folder = path.replace(/\/readme\.md$/i, "");
    return folder.split("/").at(-1) ?? folder;
  }
  return path.split("/").at(-1) ?? path;
}

function writeResultFromDto(result: WritePageResultDto): WritePageResult {
  return {
    writeNonce: result.write_nonce,
    sourceVersion: result.source_version ?? null,
  };
}

function linkValidationResultFromDto(
  result: PageLinkValidationResultDto,
): PageLinkValidationResult {
  return result;
}
