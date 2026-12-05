import * as m from "@/paraglide/messages.js";
import { confirmSpaceCreation } from "./space-creation";
import {
  LocalHomeConnectionError,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import { createPage, type PageDto } from "@/platform/pages/pages-api";
import {
  getNavigationExpandedPaths,
  saveNavigationExpandedPaths,
} from "@/platform/navigation/navigation-api";
import {
  listContentTree,
  listContentTreeChildren,
  moveContentTreeItem,
  saveContentTreeOrder,
} from "@/platform/space/content-tree-api";
import { clearMcpActiveContext, setMcpActiveContext } from "@/platform/mcp";
import {
  confirmPageCreation,
  trackOwnContentRelocation,
} from "@/features/page/page-api";
import {
  createProject,
  createSpace,
  deleteProject,
  deleteSpace,
  ensureSpaceScaffold,
  getWindowOpenIntent,
  listenProjectListChanged,
  type ProjectListChange,
  listProjects,
  listSpaces,
  openProjectWindow,
  openProject,
  openProjectFolder,
  reorderSpaces,
  showHomeInCurrentWindow,
  activateHomeProject,
  retryHomeConnection,
  recheckProjectConfiguration,
} from "@/platform/space/space-api";
import type { ProjectWindowRequestDto } from "@/platform/space/space-types";
import type { SpaceGitType } from "../model/types";

export type SpacePageDto = PageDto;

export function listRootSpaces() {
  return listProjects();
}

export function listenRootSpacesChanged(
  handler: (change: ProjectListChange) => void,
) {
  return listenProjectListChanged(handler);
}

export function retryRootCatalogue() {
  return retryHomeConnection();
}

export function recheckDegradedRoot(id: string, explicit: boolean) {
  return recheckProjectConfiguration(id, explicit);
}

export function openRootProject(id: string) {
  return openProject(id);
}

export function activateHomeRootProject(
  id: string,
  request: ProjectWindowRequestDto,
) {
  return activateHomeProject(id, request);
}

export function openRootProjectWindow(id: string) {
  return openProjectWindow(id);
}

export function getCurrentWindowOpenIntent() {
  return getWindowOpenIntent();
}

export function showHomeInCurrentRootProjectWindow() {
  return showHomeInCurrentWindow();
}

export function createRootSpace(input: {
  name: string;
  icon: string;
  description: string | undefined;
  path: string;
}) {
  return createProject(input);
}

export function projectOpenFailureMessage(error: unknown): string | undefined {
  if (error instanceof LocalHomeConnectionError) return error.message;
  if (error instanceof RuntimeCapabilityUnavailableError)
    return m.project_open_runtime_missing_capabilities();
}

export async function openRootFolderSpace(path: string) {
  try {
    return await openProjectFolder(path);
  } catch (error) {
    const message = projectOpenFailureMessage(error);
    if (message) throw new Error(message, { cause: error });
    throw error;
  }
}

export function deleteRootSpace(
  id: string,
  deleteFiles?: boolean,
  checkOnly?: boolean,
) {
  return deleteProject(id, deleteFiles, checkOnly);
}

export function listChildSpaces(rootPath: string) {
  return listSpaces(rootPath);
}

export function createChildSpace(input: {
  parentPath: string;
  name: string;
  icon: string;
  folderName: string;
  gitType: SpaceGitType;
}) {
  return confirmSpaceCreation(createSpace(input));
}

export function deleteChildSpace(
  parentPath: string,
  spaceId: string,
  deleteFiles?: boolean,
) {
  return deleteSpace(parentPath, spaceId, deleteFiles);
}

export function reorderChildSpaces(
  rootPath: string,
  orderedSpaceIds: string[],
) {
  return reorderSpaces(rootPath, orderedSpaceIds);
}

export function ensureChildSpaceScaffold(
  rootPath: string,
  childSpacePath: string,
) {
  return ensureSpaceScaffold(rootPath, childSpacePath);
}

export function createSpacePage(input: {
  spacePath: string;
  parentPath: string | null;
  title: string;
  projectPath: string | null;
}) {
  return confirmPageCreation(
    createPage({
      space: input.spacePath,
      parentPath: input.parentPath,
      title: input.title,
      allocateUniqueTitle: true,
      projectPath: input.projectPath,
    }),
  );
}

export function listSpaceContentTree(spacePath: string) {
  return listContentTree(spacePath);
}

export function listSpaceTreeChildren(
  spacePath: string,
  parentPath: string | null,
) {
  return listContentTreeChildren(spacePath, parentPath);
}

export function getSpaceExpandedPaths(spacePath: string) {
  return getNavigationExpandedPaths(spacePath);
}

export function saveSpaceExpandedPaths(spacePath: string, paths: string[]) {
  return saveNavigationExpandedPaths(spacePath, paths);
}

export function moveSpaceTreeItem(input: {
  spacePath: string;
  from: string;
  toParent: string;
  projectPath: string | null;
}) {
  return trackOwnContentRelocation(
    { spacePath: input.spacePath, path: input.from },
    () =>
      moveContentTreeItem({
        space: input.spacePath,
        from: input.from,
        toParent: input.toParent,
        projectPath: input.projectPath,
      }),
  );
}

export function saveSpaceTreeOrder(input: {
  spacePath: string;
  sections: Record<string, string[]>;
  projectPath: string | null;
}) {
  return saveContentTreeOrder({
    space: input.spacePath,
    sections: input.sections,
    projectPath: input.projectPath,
  });
}

export function clearActiveMcpContext() {
  return clearMcpActiveContext();
}

export function setActiveMcpContext(input: {
  projectPath: string;
  activeSpaceId: string | null;
}) {
  return setMcpActiveContext(input);
}

export { treeLoadTargetFailure } from "@/platform/space/content-tree-api";
