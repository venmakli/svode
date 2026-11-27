import { invokeRuntime } from "@/platform/runtime/client";
import { listenScopedSignal } from "@/platform/runtime/signals";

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

export function listenNavigationChanged(
  projectPath: string,
  handler: () => void,
): Promise<() => void> {
  return listenScopedSignal(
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
}

export function readNavigationState(
  projectPath: string,
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_read", { projectPath });
}

export function pinNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_pin", {
    projectPath,
    item,
  });
}

/** Keeps before the kept item `before`, or last without it. */
export function keepNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
  before: NavigationKeyDto | null,
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_keep", {
    projectPath,
    item,
    before,
  });
}

export function unpinNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_unpin", {
    projectPath,
    keys,
  });
}

export function unkeepNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_unkeep", {
    projectPath,
    keys,
  });
}

/** Refreshes the snapshot of a pinned or kept item; never adds one. */
export function retitleNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_retitle", {
    projectPath,
    item,
  });
}

/** Resolves an artifact or Space without recording it; null when gone. */
export function describeNavigationItem(
  projectPath: string,
  item: NavigationItemDto,
): Promise<NavigationResolvedItemDto | null> {
  return invokeRuntime<NavigationResolvedItemDto | null>(
    "navigation_describe",
    { projectPath, item },
  );
}

/** Drops targets whose absence was confirmed from pinned and kept items. */
export function forgetNavigationItems(
  projectPath: string,
  keys: NavigationKeyDto[],
): Promise<NavigationStateDto> {
  return invokeRuntime<NavigationStateDto>("navigation_forget", {
    projectPath,
    keys,
  });
}

export function getNavigationExpandedPaths(space: string): Promise<string[]> {
  return invokeRuntime<string[]>("navigation_expanded_paths", { space });
}

export function saveNavigationExpandedPaths(
  space: string,
  paths: string[],
): Promise<void> {
  return invokeRuntime<void>("navigation_save_expanded_paths", {
    space,
    paths,
  });
}
