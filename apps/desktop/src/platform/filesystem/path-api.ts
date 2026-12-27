import { homeDir } from "@tauri-apps/api/path";
import { invokeCommand } from "@/platform/native/invoke";
import { invokeHome, invokeRuntime, invokeLinkedSession } from "@/platform/runtime/client";

export function pathExists(path: string): Promise<boolean> {
  return invokeCommand<boolean>("path_exists", { path });
}

/** A prospective project root chosen from a native folder picker. */
export function projectTargetExists(path: string): Promise<boolean> {
  return invokeHome("project_target_exists", { path });
}

export function projectPathExists(
  projectPath: string,
  path: string,
): Promise<boolean> {
  return invokeRuntime("project_path_exists", { projectPath, path });
}

export type PathKindDto = "file" | "directory";

export interface LocalPathDto {
  kind: PathKindDto;
  /** A file opens for reading, a folder lists its entries. */
  readable: boolean;
}

/**
 * Whether `path` names a file or a folder and can be read; null when
 * nothing is there.
 */
export function pathKind(path: string): Promise<LocalPathDto | null> {
  return invokeCommand<LocalPathDto | null>("path_kind", { path });
}

export function projectPathKind(
  projectPath: string,
  path: string,lease?:string,
): Promise<LocalPathDto | null> {
  return lease?invokeLinkedSession(lease,"project_path_kind",{projectPath,path}):invokeRuntime("project_path_kind", { projectPath, path });
}

/** The user's home folder. */
export function homeDirectory(): Promise<string> {
  return homeDir();
}

/** Files of the project whose name contains `query`, as absolute paths. */
export function searchProjectFiles(
  projectPath: string,
  query: string,
  limit: number,lease?:string,
): Promise<string[]> {
  if(lease)return invokeLinkedSession<string[]>(lease,"search_project_files",{projectPath,query,limit});
  return invokeRuntime<string[]>("search_project_files", {
    projectPath,
    query,
    limit,
  });
}

interface LocalFileDto {
  name: string;
  bytes: number[];
  mimeType: string;
}

/** The bytes of a local file by its absolute path, as a typed blob. */
export async function readLocalFile(path: string): Promise<Blob> {
  const file = await invokeCommand<LocalFileDto>("read_file_for_upload", {
    path,
  });
  return new Blob([new Uint8Array(file.bytes)], { type: file.mimeType });
}
