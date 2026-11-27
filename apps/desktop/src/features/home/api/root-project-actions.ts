import { pickDirectory } from "@/platform/filesystem/native-file-picker";
import { projectTargetExists } from "@/platform/filesystem/path-api";
import type { CloneProgressDto } from "@/platform/git/git-types";
import { listen } from "@/platform/native/events";
import { setCurrentAppWindowTitle } from "@/platform/native/window";
import { cloneProject } from "@/platform/space/space-api";
import type { SpaceInfo } from "@/features/space";

export function pickRootProjectFolder(): Promise<string | null> {
  return pickDirectory();
}

export function rootProjectPathExists(path: string): Promise<boolean> {
  return projectTargetExists(path);
}

export function cloneRootProject(
  url: string,
  targetPath: string,
  onProgress: (progress: CloneProgressDto) => void,
): Promise<SpaceInfo> {
  return cloneProject(url, targetPath, onProgress);
}

export function listenRootProjectOpenFolderRequest(
  handler: () => void,
): Promise<() => void> {
  return listen("app-menu:open-folder", () => handler());
}

export function setRootProjectLauncherWindowTitle(): Promise<void> {
  return setCurrentAppWindowTitle("Svode");
}
