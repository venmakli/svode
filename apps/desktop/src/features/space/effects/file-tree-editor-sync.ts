import {
  getActiveContentPath,
  getActiveContentSelection,
  getActiveContentSpaceId,
} from "@/features/artifact";
import { pendingPageTitlePath, openPage } from "@/features/page/navigation";
import {
  clearEditorFileUnsaved,
  suppressEditorFileEvents,
} from "@/features/editor/file-tree-sync";

export interface FileTreeEditorSync {
  suppressPaths: (paths: string[]) => void;
  clearInitialUnsaved: (path: string) => void;
  reopenInitialPage: (fromPath: string, toPath: string) => void;
  /** Opens the initial Page at the path `relocate` gives it, if any. */
  followInitialPage: (relocate: (path: string) => string | null) => void;
}

export function createFileTreeEditorSync(
  spaceId: string,
  spacePath: string,
): FileTreeEditorSync {
  const initialSelection = getActiveContentSelection().selection;
  const initialActiveContentPath = getActiveContentPath();
  const initialActiveContentPathSpaceId = getActiveContentSpaceId();

  const initialTitlePath = initialActiveContentPath
    ? pendingPageTitlePath(spacePath, initialActiveContentPath)
    : undefined;

  const isInitialPage = (path: string) =>
    initialActiveContentPathSpaceId === spaceId &&
    initialActiveContentPath === path;

  return {
    suppressPaths: (paths) => {
      suppressEditorFileEvents(spacePath, paths);
    },
    clearInitialUnsaved: (path) => {
      if (isInitialPage(path)) {
        clearEditorFileUnsaved(spacePath, path);
      }
    },
    reopenInitialPage: (fromPath, toPath) => {
      if (!isInitialPage(fromPath)) return;
      clearEditorFileUnsaved(spacePath, fromPath);
      openPage(toPath, spaceId);
    },
    followInitialPage: (relocate) => {
      // A shown Page that followed with its session has left the path.
      if (
        initialActiveContentPathSpaceId !== spaceId ||
        !initialActiveContentPath ||
        getActiveContentSelection().selection !== initialSelection
      )
        return;
      const toPath = relocate(initialActiveContentPath);
      if (!toPath) return;
      // A server echo of this window's title save must leave the session
      // to its title handoff. External moves still open the reported Page.
      const titlePath =
        initialTitlePath ??
        pendingPageTitlePath(spacePath, initialActiveContentPath);
      const reopen = () => {
        if (getActiveContentSelection().selection !== initialSelection) return;
        clearEditorFileUnsaved(spacePath, initialActiveContentPath);
        openPage(toPath, spaceId);
      };
      if (!titlePath) return reopen();
      void titlePath.then((destination) => {
        if (destination !== toPath) reopen();
      });
    },
  };
}
