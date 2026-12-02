import { confirmSpaceCreation } from "./space-creation";
import { projectPathExists } from "@/platform/filesystem/path-api";
import {
  cloneMissingSpace as cloneMissingSpaceNative,
  cloneSpace,
  getSpaceConfig,
  listenLfsStateChanged,
  refreshLfsUnsent,
  registerClonedSpace,
  removeMissingSpace as removeMissingSpaceNative,
  saveSpaceConfig,
} from "@/platform/space/space-api";
import type { CloneProgressDto } from "@/platform/git/git-types";
import type {
  LfsMissing,
  LfsState,
  LfsUnsent,
  SpaceConfig,
  SpaceGitType,
} from "../model/types";

export interface SpaceLfsStateChanged {
  projectPath: string;
  spaceId: string | null;
  state: LfsState;
  missing: LfsMissing | null;
  unsent: LfsUnsent | null;
}

export type SpaceCloneProgress = CloneProgressDto;

export interface CloneAndRegisterSpaceInput {
  url: string;
  targetPath: string;
  parentPath: string;
  folderName: string;
  fallbackName: string;
  fallbackIcon: string;
  gitType: SpaceGitType;
}

export function spacePathExists(
  projectPath: string,
  spacePath: string,
): Promise<boolean> {
  return projectPathExists(projectPath, spacePath);
}

export async function renameSpace(input: {
  spacePath: string;
  name: string;
  projectPath: string;
}): Promise<SpaceConfig> {
  const config = await getSpaceConfig(input.spacePath);
  const nextConfig = { ...config, name: input.name };
  await saveSpaceConfig(input.spacePath, nextConfig, input.projectPath);
  return nextConfig;
}

export function cloneMissingSpace(
  input: { projectPath: string; spaceId: string },
  onProgress?: (progress: SpaceCloneProgress) => void,
): Promise<void> {
  return confirmSpaceCreation(
    cloneMissingSpaceNative(input.projectPath, input.spaceId, onProgress),
  );
}

export async function cloneAndRegisterSpace(
  input: CloneAndRegisterSpaceInput,
  onProgress: (progress: SpaceCloneProgress) => void,
): Promise<void> {
  const register = async () => {
    await confirmSpaceCreation(
      registerClonedSpace({
        parentPath: input.parentPath,
        folderName: input.folderName,
        fallbackName: input.fallbackName,
        fallbackIcon: input.fallbackIcon,
        url: input.url,
        gitType: input.gitType,
      }),
    );
  };
  await confirmSpaceCreation(
    cloneSpace(
      {
        url: input.url,
        targetPath: input.targetPath,
        projectPath: input.parentPath,
        gitType: input.gitType,
      },
      onProgress,
    ),
    register,
  );
  await register();
}

export function removeMissingSpace(input: {
  projectPath: string;
  spaceId: string;
}): Promise<void> {
  return removeMissingSpaceNative(input.projectPath, input.spaceId);
}

export function listenSpaceLfsStateChanged(
  projectPath: string,
  handler: (event: SpaceLfsStateChanged) => void,
  onRefresh?: () => void,
): Promise<() => void> {
  return listenLfsStateChanged(projectPath, handler, onRefresh);
}

/**
 * Ask for the send queues of the repositories of an open project, which
 * arrive as LFS state changes.
 */
export function requestSpaceLfsUnsent(projectPath: string): Promise<void> {
  return refreshLfsUnsent(projectPath);
}
