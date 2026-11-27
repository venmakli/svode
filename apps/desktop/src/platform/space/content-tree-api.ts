import { spaceWatchReady } from "@/platform/runtime/signals";
import { invokeRuntime } from "@/platform/runtime/client";
import type { MoveContentResultDto, TreeNodeDto } from "./space-types";

export function treeLoadTargetFailure(
  error: unknown,
): { kind: "missing" | "hidden"; path: string } | null {
  if (typeof error !== "object" || error === null) return null;
  const value = error as Record<string, unknown>;
  return (value.kind === "missing" || value.kind === "hidden") &&
    typeof value.path === "string"
    ? { kind: value.kind, path: value.path }
    : null;
}

/** Path of the Space page order file a tree order write refused as unreadable. */
export function treeOrderUnreadablePath(error: unknown): string | null {
  if (typeof error !== "object" || error === null) return null;
  const value = error as Record<string, unknown>;
  return value.kind === "tree_order_unreadable" &&
    typeof value.path === "string"
    ? value.path
    : null;
}

/**
 * Space-relative path a structural operation refused to take because its name
 * is already taken there.
 */
export function takenNamePath(error: unknown): string | null {
  if (typeof error !== "object" || error === null) return null;
  const value = error as Record<string, unknown>;
  return value.kind === "file_already_exists" && typeof value.path === "string"
    ? value.path
    : null;
}

/**
 * Space-relative path a structural operation refused to take because a
 * registered child Space owns it.
 */
export function childSpacePath(error: unknown): string | null {
  if (typeof error !== "object" || error === null) return null;
  const value = error as Record<string, unknown>;
  return value.kind === "path_in_other_space" && typeof value.path === "string"
    ? value.path
    : null;
}

export function createContentTreeFolder(input: {
  space: string;
  parentPath: string | null;
  name: string;
  projectPath: string | null;
}): Promise<string> {
  return invokeRuntime<string>("create_folder", { ...input });
}

export async function listContentTree(space: string): Promise<TreeNodeDto[]> {
  const ready = spaceWatchReady(space);
  if (ready) await ready;
  return invokeRuntime<TreeNodeDto[]>("list_content_tree", { space });
}

type DirectTreeNodeDto = Omit<TreeNodeDto, "children"> & {
  children?: TreeNodeDto[];
};

function normalizeTreeNode(node: DirectTreeNodeDto): TreeNodeDto {
  return {
    ...node,
    hasChildren: node.hasChildren ?? node.has_children,
    children: (node.children ?? []).map(normalizeTreeNode),
  };
}

export async function listContentTreeChildren(
  space: string,
  parentPath: string | null,
): Promise<TreeNodeDto[]> {
  const ready = spaceWatchReady(space);
  if (ready) await ready;
  const nodes = await invokeRuntime<DirectTreeNodeDto[]>("list_tree_children", {
    space,
    parentPath,
  });
  return nodes.map(normalizeTreeNode);
}

export interface ScopeOwnerFactsDto {
  identity:
    | "pageFile"
    | "pageDirectory"
    | "collectionDirectory"
    | "appDirectory";
  ownerPath: string;
  contentPath: string;
  hasApp: boolean;
}

export async function getScopeOwnerFacts(
  space: string,
  path: string,
): Promise<ScopeOwnerFactsDto> {
  const ready = spaceWatchReady(space);
  if (ready) await ready;
  return invokeRuntime<ScopeOwnerFactsDto>("get_scope_owner_facts", {
    space,
    path,
  });
}

export function moveContentTreeItem(input: {
  space: string;
  from: string;
  toParent: string;
  projectPath: string | null;
}): Promise<MoveContentResultDto> {
  return invokeRuntime<MoveContentResultDto>("move_content", { ...input });
}

export function renameContentTreeItem(input: {
  space: string;
  from: string;
  to: string;
  projectPath: string | null;
}): Promise<string[]> {
  return invokeRuntime<string[]>("rename_content", { ...input });
}

export function deleteContentTreeItem(input: {
  space: string;
  path: string;
  projectPath: string | null;
}): Promise<void> {
  return invokeRuntime<void>("delete_content", { ...input });
}

/**
 * Replace the passed order sections of a Space (folder key -> child names);
 * the other sections of its order.json stay as they are.
 */
export function saveContentTreeOrder(input: {
  space: string;
  sections: Record<string, string[]>;
  projectPath: string | null;
}): Promise<void> {
  return invokeRuntime<void>("save_tree_order", {
    space: input.space,
    order: input.sections,
    projectPath: input.projectPath,
  });
}
