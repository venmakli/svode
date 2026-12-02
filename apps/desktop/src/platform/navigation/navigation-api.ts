import {
  invokeRuntime,
  invokeSavedNavigation,
} from "@/platform/runtime/client";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  listenScopedSignal,
  listenRuntimeRefresh,
} from "@/platform/runtime/signals";

/**
 * Artifacts are keyed by registered Space id; no `spaceId` is the Project
 * root. An item of a fixed Collection is keyed by its identity at its owner,
 * in the Space whose Collection shows it.
 */
export type NavigationKeyDto =
  | { kind: "space"; spaceId?: string }
  | {
      kind: "page" | "collection" | "attachment" | "app";
      spaceId?: string;
      path: string;
    }
  | { kind: "session"; sessionId: string }
  | { kind: "sessionLaunch"; launchId: string }
  | ({ kind: "routine" } & NavigationRoutineDto)
  | { kind: "agentActor"; spaceId?: string; actorId: string }
  | { kind: "person"; spaceId?: string; email: string }
  | { kind: "contextItem"; spaceId?: string; itemId: string };

export interface NavigationItemDto {
  key: NavigationKeyDto;
  title: string;
  icon?: string;
}

/** A Routine by its owner and id; no `spaceId` is the Project root. */
export interface NavigationRoutineDto {
  spaceId?: string;
  ownerKind: "project" | "space" | "collection";
  ownerPath: string;
  routineId: string;
}

/**
 * A pinned or kept item as resolved by Desktop. `available` is absent for
 * sessions, which the session catalog resolves, and for items of a ready
 * Space, which their domain resolves; `openPath` is the path an
 * available artifact opens by; `routine` is the Routine whose launch kept a
 * session, which only Desktop records.
 */
export interface NavigationResolvedItemDto extends NavigationItemDto {
  available?: boolean;
  openPath?: string;
  routine?: NavigationRoutineDto;
}

export interface NavigationStateDto {
  pinned: NavigationResolvedItemDto[];
  /** Kept in Now, in keep order. */
  kept: NavigationResolvedItemDto[];
}

export async function listenNavigationChanged(
  projectPath: string,
  handler: () => void,
): Promise<() => void> {
  const detach = await listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      if (
        signal.name === "navigation:changed" &&
        signal.payload.projectPath === projectPath
      ) {
        handler();
      }
    },
  );
  try {
    const detachRefresh = await listenRuntimeRefresh((notice) => {
      if (notice.projectPath === projectPath) handler();
    });
    return () => {
      detachRefresh();
      detach();
    };
  } catch (error) {
    detach();
    throw error;
  }
}

export function readNavigationState(
  projectPath: string,
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_read",
    { projectPath },
  );
}

export function pinNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_pin",
    {
      projectPath,
      item,
    },
  );
}

/** Keeps before the kept item `before`, or last without it. */
export function keepNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
  before: NavigationKeyDto | null,
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_keep",
    {
      projectPath,
      item,
      before,
    },
  );
}

export function unpinNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_unpin",
    {
      projectPath,
      keys,
    },
  );
}

export function unkeepNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_unkeep",
    {
      projectPath,
      keys,
    },
  );
}

/** Refreshes the snapshot of a pinned or kept item; never adds one. */
export function retitleNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_retitle",
    {
      projectPath,
      item,
    },
  );
}

/** Resolves an artifact or Space without recording it; null when gone. */
export function describeNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
  saved = false,
): Promise<NavigationResolvedItemDto | null> {
  return (
    saved ? invokeSavedNavigation : invokeRuntime
  )<NavigationResolvedItemDto | null>("navigation_describe", {
    projectPath,
    item,
  });
}

/** Drops targets whose absence was confirmed from pinned and kept items. */
export function forgetNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
  saved = false,
): Promise<NavigationStateDto> {
  return (saved ? invokeSavedNavigation : invokeRuntime)<NavigationStateDto>(
    "navigation_forget",
    {
      projectPath,
      keys,
    },
  );
}

function expansionStorageKey(space: string): string {
  return `svode:private-navigation-expansion:${space}`;
}

function readPrivateExpansion(space: string): string[] {
  try {
    const value: unknown = JSON.parse(
      localStorage.getItem(expansionStorageKey(space)) ?? "[]",
    );
    return Array.isArray(value)
      ? value.filter((path): path is string => typeof path === "string")
      : [];
  } catch {
    return [];
  }
}

function savePrivateExpansion(space: string, paths: string[]): void {
  localStorage.setItem(expansionStorageKey(space), JSON.stringify(paths));
}

export async function getNavigationExpandedPaths(
  space: string,
): Promise<string[]> {
  if (isRemoteCopyKey(space)) return readPrivateExpansion(space);
  const result = await invokeRuntime<string[] | { privateClient: true }>(
    "navigation_expanded_paths",
    { space },
  );
  if (Array.isArray(result)) return result;
  if (result?.privateClient) return readPrivateExpansion(space);
  throw new Error("Invalid navigation expansion owner");
}

export async function saveNavigationExpandedPaths(
  space: string,
  paths: string[],
): Promise<void> {
  if (isRemoteCopyKey(space)) {
    savePrivateExpansion(space, paths);
    return;
  }
  const result = await invokeRuntime<void | { privateClient: true }>(
    "navigation_save_expanded_paths",
    {
      space,
      paths,
    },
  );
  if (result?.privateClient) savePrivateExpansion(space, paths);
}
