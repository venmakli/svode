import { getSpaceSnapshot } from "@/features/space";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  issueContentSource,
  readContentSource,
  revokeContentSource,
} from "@/platform/content-source/content-source-api";
import type { MediaSourceSessionDto } from "@/platform/media/media-api";
import { searchPagesByTitle } from "@/features/search";
import type { SvodeDraggedResource } from "@/features/space/resource-drag";
import {
  homeDirectory,
  pathExists,
  pathKind,
  projectPathKind,
  readLocalFile,
  searchProjectFiles,
  type PathKindDto,
} from "@/platform/filesystem/path-api";
import { inspectManagedImportSource } from "@/platform/attachments/attachments-api";
import {
  readClipboardFilePaths,
  savePastedImage,
} from "@/platform/native/clipboard";
import { openDialog } from "@/platform/native/dialog";
import { openPath } from "@/platform/native/shell";
import { readPage } from "@/platform/pages/pages-api";
import {
  attachmentKind,
  attachmentOf,
  fileName,
  folderAttachment,
  locateAttachment,
  type Attachment,
} from "../model/attachments";
import { isNetworkPath, pathKey } from "@/shared/lib/local-paths";

export {
  readClipboardFilePaths,
  savePastedImage,
};
export type { PathKindDto as LocalPathKind };

/**
 * Whether `path` names a file or a folder; null when nothing is there. A
 * link opens what it cannot read as well.
 */
export async function localPathKind(path: string): Promise<PathKindDto | null> {
  if (isRemoteCopyKey(path)) return null;
  const projectPath = getSpaceSnapshot().activeRootPath;
  if (projectPath && isHostOwnedProject(projectPath))
    return (await projectPathKind(projectPath, path))?.kind ?? null;
  return (await pathKind(path))?.kind ?? null;
}

export async function attachmentExists(path: string, device = false, sourceProject?: string): Promise<boolean> {
  if (device) return !isRemoteCopyKey(path) && pathExists(path);
  const projectPath = getSpaceSnapshot().activeRootPath;
  if (sourceProject && sourceProject !== projectPath) return false;
  if (!isHostOwnedProject(projectPath)) return isRemoteCopyKey(path) ? false : pathExists(path);
  if (!projectPath || isRemoteCopyKey(projectPath) !== isRemoteCopyKey(path)) return false;
  return (await projectPathKind(projectPath, path)) !== null;
}

/**
 * What a drop attaches: a file or a folder that can be read, else null. A
 * network share is refused without looking at it (`08` security).
 */
async function readableKind(
  path: string,
  projectPath?: string,
): Promise<PathKindDto | null> {
  if (isNetworkPath(path)) return null;
  const local = await (
    projectPath !== undefined
      ? projectPathKind(projectPath, path)
      : pathKind(path)
  ).catch(() => null);
  return local?.readable ? local.kind : null;
}

/** A web page in the browser, a folder in the file manager, a file in its app. */
export { openPath as openInSystem };

let home: Promise<string | null> | null = null;

/** The home folder `~` names; read once. */
export function homeFolder(): Promise<string | null> {
  home ??= homeDirectory().catch(() => null);
  return home;
}

/** Files the user picks on disk; nothing when the dialog is cancelled. */
export async function pickDiskFiles(): Promise<Attachment[]> {
  const picked = await openDialog({ multiple: true, directory: false });
  if (!picked) return [];
  return (Array.isArray(picked) ? picked : [picked]).map((path) =>
    attachmentOf(path, undefined, "device"),
  );
}

/** What a mention offers: pages by title, then files by name. */
export interface MentionTarget {
  kind: "page" | "file";
  attachment: Attachment;
  /** Where it lives, relative to the project. */
  location: string;
  icon: string | null;
}

const MENTION_LIMIT = 8;

export async function searchMentionTargets(
  projectPath: string,
  query: string,lease?:string,
): Promise<MentionTarget[]> {
  const remote = isRemoteCopyKey(projectPath);
  const [pages, files] = await Promise.all([
    searchPagesByTitle({ projectPath, query, limit: MENTION_LIMIT },lease).catch(
      (error) => {
        if (remote) throw error;
        return { items: [] };
      },
    ),
    searchProjectFiles(projectPath,query,MENTION_LIMIT,lease).catch((error) => {
      if (remote) throw error;
      return [];
    }),
  ]);
  const spaces = remote && !lease ? getSpaceSnapshot().spaces : [];
  const location = (path: string) => {
    for (const space of spaces) {
      if (path.startsWith(`${space.path}/`)) {
        return `${space.relativePath ?? space.name}/${path.slice(space.path.length + 1)}`;
      }
    }
    return relativeTo(projectPath, path);
  };
  const targets: MentionTarget[] = pages.items.map((item) => {
    const path = joinPath(item.spacePath, item.path);
    return {
      kind: "page",
      attachment: attachmentOf(path,item.title||item.path,"host",projectPath),
      location: location(path),
      icon: item.icon || null,
    };
  });
  for (const path of files) {
    targets.push({
      kind: "file",
      attachment: attachmentOf(path,undefined,"host",projectPath),
      location: location(path),
      icon: null,
    });
  }
  return targets;
}

/**
 * What a drop attaches (`08` R5), or the names of what is not there or
 * cannot be read: then nothing is attached.
 */
export type DroppedAttachments =
  | { ok: true; attachments: Attachment[] }
  | { ok: false; unavailable: string[]; folders?: boolean };

/** Files and folders of the OS: a folder links its directory. */
export async function droppedPathAttachments(
  paths: string[],
  remote = isRemoteCopyKey(getSpaceSnapshot().activeRootPath),
): Promise<DroppedAttachments> {
  const kinds = await Promise.all(paths.map((path) => readableKind(path)));
  const unavailable = paths.filter((_, index) => kinds[index] === null || (remote && kinds[index] === "directory"));
  if (unavailable.length > 0) {
    return {
      ok: false,
      unavailable: unavailable.map((path) => fileName(path)),
      ...(remote && kinds.includes("directory") ? { folders: true } : {}),
    };
  }
  return {
    ok: true,
    attachments: paths.map((path, index) =>
      kinds[index] === "directory"
        ? folderAttachment(path, undefined, "device")
        : attachmentOf(path, undefined, "device"),
    ),
  };
}

/**
 * A sidebar resource: a page by its title, as an `@` mention gives it, a
 * file by its name, a folder or a collection by its directory.
 */
export async function droppedResourceAttachment(
  resource: SvodeDraggedResource,
  executionProject=getSpaceSnapshot().activeRootPath,requireExact=false,
):Promise<DroppedAttachments> {
  if ((requireExact||isRemoteCopyKey(executionProject)||isRemoteCopyKey(resource.projectPath)) && resource.projectPath!==executionProject) {
    return { ok: false, unavailable: [resource.title || resource.relativePath] };
  }
  const title = resource.title || undefined;
  const name = title ?? fileName(resource.relativePath);
  const relative = resource.relativePath.split(/[\\/]/);
  if (
    /^([\\/]|[A-Za-z]:)/.test(resource.relativePath) ||
    relative.includes("..")
  ) {
    return { ok: false, unavailable: [name] };
  }
  let path = joinPath(resource.spacePath, resource.relativePath);
  // The tree names a collection or folder by its README; its directory is meant.
  if (resource.kind !== "file" && /[\\/]README\.md$/i.test(path)) {
    path = path.replace(/[\\/]README\.md$/i, "");
  }
  const kind = await readableKind(path, resource.projectPath);
  if (kind === null) return { ok: false, unavailable: [name] };
  if (kind === "file") {
    return {
      ok: true,
      attachments: [
        attachmentKind(path) === "page"
          ? attachmentOf(path,title,"host",resource.projectPath)
          : attachmentOf(path,undefined,"host",resource.projectPath),
      ],
    };
  }
  if (resource.kind === "file") {
    // A page with its own directory is its README.
    const readme = joinPath(path, "README.md");
    if ((await readableKind(readme, resource.projectPath)) === "file") {
      return { ok: true, attachments: [attachmentOf(readme,name,"host",resource.projectPath)] };
    }
  }
  return { ok: true, attachments: [folderAttachment(path,name,"host",resource.projectPath)] };
}

const IMAGE_PREVIEW_LIMIT = 10 * 1024 * 1024;

/** A thumbnail of a local image within a size bound; null beyond it. */
export async function readImagePreview(path: string, device = false, sourceProject?: string): Promise<Blob | null> {
  const state = getSpaceSnapshot();
  const projectPath = state.activeRootPath;
  if (!device && sourceProject && sourceProject !== projectPath) return null;
  // External-copy badges retain their existing no-hover-byte behaviour.
  if (!device && isRemoteCopyKey(projectPath)) return null;
  if (!device && projectPath && isHostOwnedProject(projectPath)) {
    // An explicit device selection remains device-local. A project image,
    // however, has only the addressed Host's source; not a path-based retry.
    const root = state.rootSpaces.find((space) => space.path === projectPath);
    const location = locateAttachment(path, [...(root ? [root] : []), ...state.spaces]);
    if (!location) return null;
    const handle = await issueContentSource<MediaSourceSessionDto>({
      projectPath,
      spaceId: location.spaceId === root?.id ? null : location.spaceId,
      targetPath: location.path,
    }, "image");
    try {
      if (handle.sizeBytes > IMAGE_PREVIEW_LIMIT) return null;
      const bytes = await readContentSource(handle);
      return new Blob([new Uint8Array(bytes)], { type: handle.mimeType });
    } finally {
      await revokeContentSource(handle).catch(() => undefined);
    }
  }
  if (isRemoteCopyKey(path)) return null;
  const source = await inspectManagedImportSource(path);
  if (source.sizeBytes > IMAGE_PREVIEW_LIMIT) return null;
  return readLocalFile(path);
}

export interface PagePreview {
  title: string;
  lines: string[];
}

/** The title and first lines of a page in the Space at `spacePath`. */
export async function readPagePreview(
  spacePath: string,
  path: string,
): Promise<PagePreview> {
  const page = await readPage(spacePath, path);
  const lines = page.body
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .slice(0, 3);
  return { title: page.meta.title, lines };
}

function joinPath(base: string, path: string): string {
  return `${base.replace(/[\\/]+$/, "")}/${path.replace(/^[\\/]+/, "")}`;
}

export function relativeTo(root: string, path: string): string {
  const prefix = `${root.replace(/[\\/]+$/, "")}/`;
  return path.startsWith(prefix) ? path.slice(prefix.length) : path;
}

/** History is not file authority. Only the active local project's own probe
 * can admit a path again, including its containment and symlink checks. */
export async function forkAttachment(projectPath: string, path: string, name: string) {
  const root = pathKey(projectPath).replace(/\/$/, "");
  if (
    !pathKey(path).startsWith(root + "/") ||
    path.split(/[\\/]/).includes("..") ||
    getSpaceSnapshot().activeRootPath !== projectPath ||
    isRemoteCopyKey(projectPath) ||
    isRemoteCopyKey(path)
  ) return null;
  const kind = await readableKind(path, projectPath);
  if (!kind || getSpaceSnapshot().activeRootPath !== projectPath) return null;
  return kind === "directory"
    ? folderAttachment(path, name, "host", projectPath)
    : attachmentOf(path, name, "host", projectPath);
}
