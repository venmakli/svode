import { toast } from "sonner";
import { RemoteRuntimeActionError } from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";
import { publishPageFilenameWarnings } from "@/features/page";
import {
  PageCreationUnconfirmed,
  convertPageToLeaf,
  duplicatePage,
  takenNameMessage,
} from "@/features/page/page-api";
import type { TreeNode } from "../model/types";
import {
  convertTreeBareFolderToCollection,
  convertTreePageToCollection,
  createTreeFolder,
  createTreePage,
  createBareFolderPage,
  resolveTreeChildTarget,
} from "../api/content-tree-actions";
import { useSpaceStore, type SpaceInfo } from "../model";
import { signalCreatedArtifact } from "@/features/navigation";

function isTreePathExpanded(spaceId: string, path: string): boolean {
  return (
    useSpaceStore.getState().expandedPaths[spaceId]?.includes(path) ?? false
  );
}

interface UseFileTreeItemCreateInput {
  node: TreeNode;
  spaceId: string;
  space: SpaceInfo | undefined;
  bareFolder: boolean;
  activeRootPath: string | null;
  openPage: (path: string, spaceId: string) => void;
  openCollectionOwner: (path: string, spaceId: string) => void;
  reloadTreeParent: (
    spaceId: string,
    parentPath?: string | null,
  ) => Promise<void>;
  reloadTreePathParent: (spaceId: string, path: string) => Promise<void>;
  reloadTreePathParents: (spaceId: string, paths: string[]) => Promise<void>;
  removeTreePath: (spaceId: string, path: string) => void;
  toggleExpanded: (spaceId: string, path: string) => void;
  onBeforeNavigation?: () => Promise<boolean>;
}

export function useFileTreeItemCreate({
  node,
  spaceId,
  space,
  bareFolder,
  activeRootPath,
  openPage,
  openCollectionOwner,
  reloadTreeParent,
  reloadTreePathParent,
  reloadTreePathParents,
  removeTreePath,
  toggleExpanded,
  onBeforeNavigation,
}: UseFileTreeItemCreateInput) {
  async function handleNewPage() {
    if (!space) return;
    if (onBeforeNavigation && !(await onBeforeNavigation())) return;
    try {
      const { parentPath, parentNodePath } = await resolveTreeChildTarget({
        spacePath: space.path,
        node,
        projectPath: activeRootPath,
      });
      const page = await createTreePage({
        spacePath: space.path,
        parentPath,
        title: String(m.editor_untitled()),
        projectPath: activeRootPath,
      });
      publishPageFilenameWarnings(page.warnings);
      if (parentNodePath !== node.path) {
        removeTreePath(spaceId, node.path);
        await reloadTreePathParent(spaceId, node.path);
      }
      await reloadTreeParent(spaceId, parentPath);
      if (!isTreePathExpanded(spaceId, parentNodePath)) {
        toggleExpanded(spaceId, parentNodePath);
      }
      openPage(page.path, spaceId);
      signalCreatedArtifact(spaceId, page.path);
      toast.success(m.toast_page_created());
    } catch (err) {
      if (err instanceof PageCreationUnconfirmed) return;
      if (err instanceof RemoteRuntimeActionError) {
        toast.error(err.message);
        return;
      }
      console.error("Failed to create page:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  async function handleMakePage() {
    if (!space || !bareFolder) return;
    if (onBeforeNavigation && !(await onBeforeNavigation())) return;
    try {
      const readmePath = await createBareFolderPage({
        spacePath: space.path,
        folderPath: node.path,
        title: node.title,
        projectPath: activeRootPath,
      });
      await reloadTreePathParent(spaceId, node.path);
      await reloadTreeParent(spaceId, node.path);
      openPage(readmePath, spaceId);
      signalCreatedArtifact(spaceId, readmePath);
    } catch (err) {
      if (err instanceof PageCreationUnconfirmed) return;
      if (err instanceof RemoteRuntimeActionError) {
        toast.error(err.message);
        return;
      }
      console.error("Failed to make page:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  async function handleMakeCollection() {
    if (!space || node.has_schema) return;
    if (onBeforeNavigation && !(await onBeforeNavigation())) return;
    try {
      if (bareFolder) {
        const ownerPage = await convertTreeBareFolderToCollection({
          spacePath: space.path,
          folderPath: node.path,
          projectPath: activeRootPath,
        });
        await reloadTreePathParent(spaceId, node.path);
        await reloadTreeParent(spaceId, node.path);
        openCollectionOwner(ownerPage.path, spaceId);
        signalCreatedArtifact(spaceId, ownerPage.path);
        return;
      }

      const readmePage = await convertTreePageToCollection({
        spacePath: space.path,
        filePath: node.path,
        projectPath: activeRootPath,
      });
      await reloadTreePathParent(spaceId, node.path);
      await reloadTreeParent(
        spaceId,
        readmePage.path.replace(/\/readme\.md$/i, ""),
      );
      openCollectionOwner(readmePage.path, spaceId);
    } catch (err) {
      console.error("Failed to make collection:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  async function handleMakeLeaf() {
    if (!space || bareFolder) return;
    if (onBeforeNavigation && !(await onBeforeNavigation())) return;
    try {
      const leaf = await convertPageToLeaf({
        spacePath: space.path,
        filePath: node.path,
        projectPath: activeRootPath,
      });
      await reloadTreePathParents(spaceId, [node.path, leaf.path]);
      openPage(leaf.path, spaceId);
    } catch (err) {
      console.error("Failed to make regular page:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  async function handleDuplicate() {
    if (!space || bareFolder) return;
    if (onBeforeNavigation && !(await onBeforeNavigation())) return;
    try {
      const duplicated = await duplicatePage({
        spacePath: space.path,
        filePath: node.path,
        projectPath: activeRootPath,
      });
      publishPageFilenameWarnings(duplicated.warnings);
      await reloadTreePathParent(spaceId, duplicated.path);
      openPage(duplicated.path, spaceId);
      signalCreatedArtifact(spaceId, duplicated.path);
    } catch (err) {
      console.error("Failed to duplicate page:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  async function handleNewFolder() {
    if (!space) return;
    try {
      const { parentPath, parentNodePath } = await resolveTreeChildTarget({
        spacePath: space.path,
        node,
        projectPath: activeRootPath,
      });
      await createTreeFolder({
        spacePath: space.path,
        parentPath,
        name: m.space_new_folder(),
        projectPath: activeRootPath,
      });
      if (parentNodePath !== node.path) {
        removeTreePath(spaceId, node.path);
        await reloadTreePathParent(spaceId, node.path);
      }
      await reloadTreeParent(spaceId, parentPath);
      if (!isTreePathExpanded(spaceId, parentNodePath)) {
        toggleExpanded(spaceId, parentNodePath);
      }
    } catch (err) {
      console.error("Failed to create folder:", err);
      toast.error(takenNameMessage(err, space.name) ?? m.toast_error());
    }
  }

  return {
    handleDuplicate,
    handleMakeCollection,
    handleMakeLeaf,
    handleMakePage,
    handleNewFolder,
    handleNewPage,
  };
}
