import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { GitPublicationSpaceClass } from "@/platform/git/publication-errors";
import * as m from "@/paraglide/messages.js";

/**
 * A project publication stopped by Spaces whose versions, referenced by the
 * project, are not available from their sources.
 */
export interface GitPublicationBlock {
  /** The project repository whose gitlinks name the Spaces. */
  project: string;
  /** One entry per Space, `path` relative to the project root. */
  spaces: { path: string; class: GitPublicationSpaceClass }[];
}

export interface GitPublicationBlockedSpace {
  /** The gitlink path relative to the project root. */
  path: string;
  class: GitPublicationSpaceClass;
  /** The Space name, or its gitlink path when no current Space is there. */
  name: string;
  namedByPath: boolean;
  /** The Space location whose repository access applies to this entry. */
  spacePath: string;
  /** Repository access of the Space is confirmed read-only. */
  readOnly: boolean;
  /** The user can publish this Space's local commits. */
  publishable: boolean;
}

/** Classes that need a Space version published before the project. */
const PUBLISH_FIRST: ReadonlySet<GitPublicationSpaceClass> = new Set([
  "local_commits",
  "outside_branch",
  "missing",
]);

/**
 * The Dialog title and the sync status of a publication stopped by these
 * Spaces: publish them first while any version needs publishing, otherwise
 * the Spaces only could not be verified.
 */
export function publicationBlockCopy(
  spaces: readonly { class: GitPublicationSpaceClass }[],
): { title: string; status: string } {
  const verify =
    spaces.length > 0 &&
    spaces.every((space) => !PUBLISH_FIRST.has(space.class));
  return verify
    ? {
        title: m.git_publication_block_verify_failed_title(),
        status: m.git_sync_publication_verify_failed_status(),
      }
    : {
        title: m.git_publication_block_title(),
        status: m.git_sync_publication_blocked_status(),
      };
}

export interface PublicationBlockContext {
  projectPath: string | null;
  spaces: readonly { name: string; path: string; relativePath?: string }[];
}

/** The location of each Space the block names, as the app knows it. */
export function publicationBlockSpacePaths(
  block: GitPublicationBlock,
  context: PublicationBlockContext,
): string[] {
  return block.spaces.flatMap((space) => {
    const known = knownSpace(block, space.path, context);
    return known
      ? [known.path]
      : isRemoteCopyKey(block.project)
        ? []
        : [joinPath(block.project, space.path)];
  });
}

/**
 * Names each blocked Space by the project's Spaces and marks local commits
 * as publishable unless the Space's access is confirmed read-only.
 */
export function publicationBlockedSpaces(
  block: GitPublicationBlock,
  context: PublicationBlockContext,
  readOnlyPaths: ReadonlySet<string>,
): GitPublicationBlockedSpace[] {
  return block.spaces.map((entry) => {
    const space = knownSpace(block, entry.path, context);
    const spacePath = space?.path ?? joinPath(block.project, entry.path);
    const readOnly = readOnlyPaths.has(spacePath);
    return {
      path: entry.path,
      class: entry.class,
      name: space?.name || entry.path,
      namedByPath: !space?.name,
      spacePath,
      readOnly,
      publishable:
        entry.class === "local_commits" &&
        !readOnly &&
        (!isRemoteCopyKey(block.project) || !!space),
    };
  });
}

function knownSpace(
  block: GitPublicationBlock,
  path: string,
  context: PublicationBlockContext,
) {
  if (isRemoteCopyKey(block.project)) {
    return context.projectPath === block.project
      ? context.spaces.find(
          (space) =>
            repositoryLocationKey(space.relativePath ?? "") ===
            repositoryLocationKey(path),
        )
      : undefined;
  }
  const locations = new Set([joinPath(block.project, path)]);
  if (context.projectPath) locations.add(joinPath(context.projectPath, path));
  return context.spaces.find((space) =>
    locations.has(repositoryLocationKey(space.path)),
  );
}

/** The location of a gitlink path inside the project repository. */
export function blockedSpaceLocation(project: string, path: string) {
  return joinPath(project, path);
}

/** One identity for the same list of Spaces and classes. */
export function publicationBlockKey(block: GitPublicationBlock) {
  return JSON.stringify([
    repositoryLocationKey(block.project),
    block.spaces.map((space) => [space.path, space.class]),
  ]);
}

function joinPath(root: string, path: string) {
  return `${repositoryLocationKey(root)}/${repositoryLocationKey(path)}`;
}

/** A path compared with forward slashes and no trailing slash. */
export function repositoryLocationKey(path: string) {
  return path.replace(/\\/g, "/").replace(/\/+$/, "");
}
