import { create } from "zustand";
import {
  changeActiveContentProject,
  isContentQuitHeld,
  prepareActiveContentDeactivation,
} from "@/features/artifact";
import {
  getActiveCopySession,
  isHostOwnedProject,
  setActiveHostOwnedProject,
  isRemoteCopyKey,
  setActiveCopySession,
} from "@/platform/runtime/copy-address";
import {
  LocalHomeConnectionError,
  RuntimeCopySupersededError,
  RuntimeCreationNeedsCheck,
  RuntimeOutcomeUnknownError,
} from "@/platform/runtime/client";
import { getNativeErrorMessage } from "@/platform/native/errors";
import * as m from "@/paraglide/messages.js";
import { logTiming, nowMs } from "@/shared/lib/performance";
import * as spaceActions from "../api/space-store-actions";
import {
  createEmptyLoadedSpaceTreeState,
  createSpaceTreeState,
  createTreeActivityPatch,
  hasSpaceExpandedPaths,
  isSpaceTreeLoaded,
  removeSpaceTreeState,
  shouldValidateSpaceTree,
  type SpaceTreeState,
} from "./space-tree-state";
import type {
  LfsStatus,
  ProjectWindowRequest,
  RootEntryResult,
  SpaceGitType,
  SpaceInfo,
  WindowOpenIntent,
} from "./types";

export interface SpaceState extends SpaceTreeState {
  // Root spaces (projects on the home page)
  rootSpaces: SpaceInfo[];
  rootsLoaded: boolean;
  rootListError: string | null;
  rootListRetry: "checking" | "checked" | null;
  activeRootDegradedRoute: boolean;
  activeRootId: string | null;
  activeRootName: string | null;
  activeRootIcon: string | null;
  activeRootPath: string | null;
  /** The LFS status of the active project's own repository, the root Space. */
  activeRootLfs: LfsStatus;

  // Nested spaces inside the active project
  spaces: SpaceInfo[];
  /** A successfully read list is required before absence can mean missing. */
  spacesStatus: "pending" | "ready" | "unavailable";
  activeSpaceId: string | null;

  isLoadingRoots: boolean;
  isLoadingSpaces: boolean;
  explicitHome: boolean;

  // Root (project) methods
  loadRootSpaces: () => Promise<SpaceInfo[]>;
  retryRootSpaces: () => Promise<void>;
  /** Reads the project list again after it changed on disk. */
  refreshRootSpaces: (ownsCatalogue?: () => boolean) => Promise<void>;
  /** Opens the project's Space in this window; its active project only records the opening. */
  openRoot: (
    id: string,
    beforeEnter?: () => Promise<boolean>,
  ) => Promise<RootEntryResult>;
  /** Makes the project the active project of Home; `request` goes to its other window. */
  activateHomeRoot: (
    id: string,
    request: ProjectWindowRequest,
  ) => Promise<RootEntryResult>;
  openRootWindow: (id: string) => Promise<void>;
  createRoot: (
    name: string,
    icon: string,
    description: string | undefined,
    path: string,
  ) => Promise<SpaceInfo>;
  openRootFolder: (path: string) => Promise<SpaceInfo>;
  deleteRoot: (
    id: string,
    deleteFiles?: boolean,
    checkOnly?: boolean,
  ) => Promise<void>;
  forgetRoot: (id: string) => void;
  dropSavedBindings: (ids: string[]) => void;
  getWindowOpenIntent: () => Promise<WindowOpenIntent | null>;
  goHome: () => void;

  // Space methods
  loadSpaces: (rootPath: string) => Promise<void>;
  openSpace: (id: string) => Promise<void>;
  createSpace: (
    parentPath: string,
    name: string,
    icon: string,
    folderName: string,
    gitType: SpaceGitType,
  ) => Promise<SpaceInfo>;
  deleteSpace: (
    parentPath: string,
    spaceId: string,
    deleteFiles?: boolean,
  ) => Promise<void>;
  reorderSpaces: (orderedSpaceIds: string[]) => Promise<void>;
  clearActiveSpace: () => void;
  patchSpaceMetadata: (
    spacePath: string,
    updates: { name?: string; icon?: string; description?: string },
  ) => void;
  patchSpaceSchemaCapability: (spaceId: string, hasSchema: boolean) => void;
  patchSpaceAppCapability: (spaceId: string, hasApp: boolean) => void;
  /** Reads the configs of the active project and its spaces again. */
  recheckSpaceConfigs: (explicit?: boolean) => Promise<void>;
}

/** The active project or one of its spaces has a config that cannot be read. */
export function selectHasUnreadableConfig(state: SpaceState): boolean {
  return (
    state.rootSpaces.some(
      (space) => space.id === state.activeRootId && space.configUnreadable,
    ) || state.spaces.some((space) => space.configUnreadable)
  );
}

/** Active space id: nested space if selected, otherwise root project */
export function selectActiveSpaceId(state: SpaceState): string | null {
  return state.activeSpaceId ?? state.activeRootId;
}

/** Active space path: nested space if selected, otherwise root project */
export function selectActiveSpacePath(state: SpaceState): string {
  if (state.activeSpaceId) {
    const space = state.spaces.find((w) => w.id === state.activeSpaceId);
    if (space) return space.path;
  }
  return state.activeRootPath ?? "";
}

export function upsertSpaceSnapshot(
  spaces: readonly SpaceInfo[],
  snapshot: SpaceInfo,
): SpaceInfo[] {
  const index = spaces.findIndex((space) => space.id === snapshot.id);
  if (index === -1) return [...spaces, snapshot];
  return spaces.map((space, currentIndex) =>
    currentIndex === index
      ? isRemoteCopyKey(snapshot.id)
        ? {
            machineName: space.machineName,
            machineAddress: space.machineAddress,
            ...snapshot,
          }
        : snapshot
      : space,
  );
}

function syncMcpContext(
  state: SpaceState,
  activeSpaceId = state.activeSpaceId,
) {
  if (!state.activeRootId || !state.activeRootPath || !state.activeRootName) {
    spaceActions
      .clearActiveMcpContext()
      .catch((err) => console.warn("mcp_clear_active_context failed:", err));
    return;
  }

  if (isRemoteCopyKey(state.activeRootPath)) return;

  spaceActions
    .setActiveMcpContext({
      projectPath: state.activeRootPath,
      activeSpaceId,
    })
    .catch((err) => console.warn("mcp_set_active_context failed:", err));
}

let loadingSpaces = 0;
let rootBindingEpoch = 0;
let rootCatalogueRequest = 0;
let rootCataloguePublished = 0;
let rootCatalogueLoad: number | undefined;
let rootCatalogueRetry = 0;

// The active opening changes even when returning to an identical root id.
let rootOpeningEpoch = 0;
export function getRootOpeningEpoch(): number {
  return rootOpeningEpoch;
}
let copySwitchPending = false;
let localOpenings = 0;
let rootEntries = 0;

/** A native binding can have changed before its renderer adopts the reply. */
export function hasPendingRootEntry() {
  return copySwitchPending || localOpenings !== 0 || rootEntries !== 0;
}

function retainActiveCopy(
  projects: SpaceInfo[],
  current: SpaceState,
): SpaceInfo[] {
  if (
    !isRemoteCopyKey(current.activeRootPath) &&
    !current.activeRootDegradedRoute
  )
    return projects;
  const copy = current.rootSpaces.find(
    (project) => project.id === current.activeRootId,
  );
  // A degraded window keeps its config snapshot, but the live owner's
  // restriction wins in both directions, including after explicit retry.
  if (
    !copy ||
    copy.projectRestriction ||
    projects.some(
      (project) => project.id === copy.id && project.projectRestriction,
    )
  )
    return projects;
  return upsertSpaceSnapshot(projects, copy);
}

// A registry notification can repeat the very snapshot just checked.
function catalogueSnapshot(projects: SpaceInfo[], current: SpaceState) {
  const rootSpaces = retainActiveCopy(projects, current);
  const unchanged =
    current.rootListRetry === "checked" &&
    current.rootListError === null &&
    rootSpaces.length === current.rootSpaces.length &&
    rootSpaces.every((row, index) => {
      const previous = current.rootSpaces[index];
      return (
        row.id === previous.id &&
        row.status === previous.status &&
        row.projectRestriction === previous.projectRestriction
      );
    });
  return {
    rootSpaces,
    rootsLoaded: true,
    rootListError: null,
    rootListRetry:
      current.rootListRetry === "checking" || unchanged
        ? current.rootListRetry
        : null,
  };
}

function rootCatalogueOwner() {
  const binding = rootBindingEpoch;
  const opening = rootOpeningEpoch;
  return () => binding === rootBindingEpoch && opening === rootOpeningEpoch;
}

// An older reply can publish while a newer read is pending, but never
// displace a published snapshot or cross an explicit retry boundary.
function beginRootCatalogueRead(ownsCatalogue = () => true) {
  const binding = rootBindingEpoch;
  const request = ++rootCatalogueRequest;
  return () => {
    if (
      binding !== rootBindingEpoch ||
      request < rootCataloguePublished ||
      !ownsCatalogue()
    )
      return false;
    rootCataloguePublished = request;
    return true;
  };
}

/** Refresh the held local Home catalogue after a refusal without re-admitting
 * any project or retrying the original operation. */
export async function refreshRootCatalogueOnFailure<T>(
  action: () => Promise<T>,
  shouldRefresh: (error: unknown) => boolean = () => true,
): Promise<T> {
  const ownsCatalogue = rootCatalogueOwner();
  const retry = rootCatalogueRetry;
  try {
    return await action();
  } catch (error) {
    if (
      ownsCatalogue() &&
      retry === rootCatalogueRetry &&
      !(error instanceof RuntimeCopySupersededError) &&
      !(error instanceof RuntimeCreationNeedsCheck) &&
      !(error instanceof RuntimeOutcomeUnknownError) &&
      shouldRefresh(error)
    ) {
      void useSpaceStore.getState().refreshRootSpaces(ownsCatalogue);
    }
    throw error;
  }
}

export function registerRootSpace(space: SpaceInfo): void {
  rootBindingEpoch += 1;
  useSpaceStore.setState((state) => ({
    rootSpaces: upsertSpaceSnapshot(state.rootSpaces, space),
    rootsLoaded: true,
  }));
}

const NO_LFS: LfsStatus = { state: "n/a", missing: null, unsent: null };

export const useSpaceStore = create<SpaceState>((set, get) => ({
  rootSpaces: [],
  rootsLoaded: false,
  rootListError: null,
  rootListRetry: null,
  activeRootDegradedRoute: false,
  activeRootId: null,
  activeRootName: null,
  activeRootIcon: null,
  activeRootPath: null,
  activeRootLfs: NO_LFS,
  spaces: [],
  spacesStatus: "pending",
  activeSpaceId: null,
  isLoadingRoots: false,
  isLoadingSpaces: false,
  explicitHome: false,
  ...createSpaceTreeState<SpaceState>(set, get),

  loadRootSpaces: async () => {
    const publish = beginRootCatalogueRead();
    const load = rootCatalogueRequest;
    rootCatalogueLoad = load;
    set({ isLoadingRoots: true });
    try {
      const projects = await spaceActions.listRootSpaces();
      if (!publish()) return get().rootSpaces;
      set(catalogueSnapshot(projects, get()));
      return projects;
    } catch (err) {
      console.error("Failed to load projects:", err);
      if (!publish()) return get().rootSpaces;
      if (get().rootListRetry || err instanceof LocalHomeConnectionError) {
        set({
          rootsLoaded: true,
          rootListError: getNativeErrorMessage(err),
          rootListRetry: get().rootListRetry === "checking" ? "checking" : null,
        });
        return get().rootSpaces;
      }
      set({ rootSpaces: retainActiveCopy([], get()), rootsLoaded: true });
      return [];
    } finally {
      if (load === rootCatalogueLoad) {
        rootCatalogueLoad = undefined;
        set({ isLoadingRoots: get().rootListRetry === "checking" });
      }
    }
  },

  retryRootSpaces: async () => {
    if (get().rootListRetry === "checking") return;
    const ownsCatalogue = rootCatalogueOwner();
    rootCatalogueRetry++;
    let publish = beginRootCatalogueRead(ownsCatalogue);
    publish();
    rootCatalogueLoad = undefined;
    set({ isLoadingRoots: true, rootListRetry: "checking" });
    try {
      await spaceActions.retryRootCatalogue();
      if (!ownsCatalogue()) return;
      publish = beginRootCatalogueRead(ownsCatalogue);
      const projects = await spaceActions.listRootSpaces();
      if (publish()) set(catalogueSnapshot(projects, get()));
    } catch (err) {
      if (publish()) set({ rootListError: getNativeErrorMessage(err) });
    } finally {
      set({
        rootListRetry: ownsCatalogue() ? "checked" : null,
        isLoadingRoots:
          rootCatalogueLoad !== undefined &&
          rootCatalogueLoad > rootCataloguePublished,
      });
    }
  },

  // Another process or window changed the list, or an operation refused an
  // outdated row. Keep the shown list when it cannot be read.
  refreshRootSpaces: async (ownsCatalogue) => {
    const publish = beginRootCatalogueRead(ownsCatalogue);
    try {
      const projects = await spaceActions.listRootSpaces();
      if (publish()) set(catalogueSnapshot(projects, get()));
    } catch (err) {
      console.warn("Failed to read the project list again:", err);
      if (err instanceof LocalHomeConnectionError && publish())
        set({
          rootsLoaded: true,
          rootListError: err.message,
          rootListRetry: get().rootListRetry === "checking" ? "checking" : null,
        });
    }
  },

  openRoot: (id, beforeEnter) => {
    const open = () => spaceActions.openRootProject(id);
    return switchRoot(
      id,
      isRemoteCopyKey(id) ? open : () => refreshRootCatalogueOnFailure(open),
      { records: true, beforeEnter },
    );
  },

  activateHomeRoot: (id, request) => {
    const project = get().rootSpaces.find((item) => item.id === id);
    if (project?.projectRestriction && project.status !== "ready")
      return Promise.resolve("failed");
    if (get().activeRootId === id) return Promise.resolve("opened");
    const activate = () => spaceActions.activateHomeRootProject(id, request);
    // Home also performs a passive Focus on first entry. Its list is already
    // owned by the catalogue reader, and a failure must never drive a loop.
    return switchRoot(
      id,
      request.kind === "focus" || isRemoteCopyKey(id)
        ? activate
        : () => refreshRootCatalogueOnFailure(activate),
      { records: false },
    );
  },

  openRootWindow: (id: string) => {
    const open = () => spaceActions.openRootProjectWindow(id);
    return isRemoteCopyKey(id) ? open() : refreshRootCatalogueOnFailure(open);
  },

  createRoot: async (name, icon, description, path) => {
    const ws = await refreshRootCatalogueOnFailure(() =>
      spaceActions.createRootSpace({ name, icon, description, path }),
    );
    registerRootSpace(ws);
    return ws;
  },

  openRootFolder: async (path: string) => {
    const ws = await refreshRootCatalogueOnFailure(() =>
      spaceActions.openRootFolderSpace(path),
    );
    registerRootSpace(ws);
    return ws;
  },

  deleteRoot: async (id, deleteFiles, checkOnly) => {
    await spaceActions.deleteRootSpace(id, deleteFiles, checkOnly);
    get().forgetRoot(id);
  },

  dropSavedBindings: (ids) => {
    // Unbinding a machine is not deleting its project. Preserve the active
    // snapshot, copy-session fence and unsaved work even though Home forgets
    // the saved record. An older in-flight discovery read cannot resurrect it.
    rootBindingEpoch += 1;
    set((state) => ({
      rootSpaces: state.rootSpaces.filter(
        (project) => !ids.includes(project.id),
      ),
    }));
  },

  forgetRoot: (id) => {
    rootBindingEpoch += 1;
    const { activeRootId } = get();
    if (activeRootId === id) setActiveHostOwnedProject(undefined);
    set((s) => ({
      rootSpaces: s.rootSpaces.filter((w) => w.id !== id),
      ...(activeRootId === id
        ? {
            activeRootId: null,
            activeRootName: null,
            activeRootIcon: null,
            activeRootPath: null,
            activeRootDegradedRoute: false,
            activeRootLfs: NO_LFS,
            spaces: [],
            spacesStatus: "pending",
            activeSpaceId: null,
            ...createEmptyLoadedSpaceTreeState(),
          }
        : {}),
    }));
    if (activeRootId === id) {
      rootOpeningEpoch += 1;
      setActiveCopySession(undefined);
      spaceActions
        .clearActiveMcpContext()
        .catch((err) => console.warn("mcp_clear_active_context failed:", err));
    }
  },

  getWindowOpenIntent: async () => {
    try {
      return await spaceActions.getCurrentWindowOpenIntent();
    } catch {
      return null;
    }
  },

  // The active project stays active on Home without a restart.
  goHome: () => {
    if (!get().explicitHome) rootOpeningEpoch += 1;
    set({ explicitHome: true });
    spaceActions
      .showHomeInCurrentRootProjectWindow()
      .catch((err) => console.warn("show_home_in_current_window failed:", err));
  },

  loadSpaces: async (rootPath: string) => {
    if (get().activeRootPath !== rootPath) return;
    const request = ++loadingSpaces;
    const copySession = getActiveCopySession();
    const isCurrent = () =>
      get().activeRootPath === rootPath &&
      request === loadingSpaces &&
      getActiveCopySession() === copySession;
    set({ isLoadingSpaces: true, spacesStatus: "pending" });
    try {
      const spaces = await spaceActions.listChildSpaces(rootPath);
      if (!isCurrent()) return;
      set({ spaces, spacesStatus: "ready" });
      syncMcpContext(get(), get().activeSpaceId);
    } catch (err) {
      if (!isCurrent()) return;
      console.error("Failed to load spaces:", err);
      // A missing transport is not evidence of an empty remote project.
      set({
        spacesStatus: "unavailable",
        ...(!isRemoteCopyKey(rootPath) ? { spaces: [] } : {}),
      });
    } finally {
      if (isCurrent()) set({ isLoadingSpaces: false });
    }
  },

  openSpace: async (id: string) => {
    const startedAt = nowMs();
    const space = get().spaces.find((w) => w.id === id);
    const treeWasLoaded = isSpaceTreeLoaded(get(), id);

    if (!space || space.status !== "ready") {
      logTiming("space.open", startedAt, {
        spaceId: id,
        cachedTree: treeWasLoaded,
        ready: false,
        treeLoaded: treeWasLoaded,
      });
      return;
    }

    const activeRootPath = get().activeRootPath;
    const needsTreeValidation = shouldValidateSpaceTree(get(), id);
    set({ activeSpaceId: id });
    syncMcpContext(get(), id);

    if (needsTreeValidation) {
      set((state) => createTreeActivityPatch(state, id, treeWasLoaded, true));
    }

    const validateTree = () => {
      if (get().activeSpaceId !== id) return;
      if (needsTreeValidation || shouldValidateSpaceTree(get(), id)) {
        void get().ensureTreeLoaded(id);
      } else if (!hasSpaceExpandedPaths(get(), id)) {
        void get().loadExpandedPaths(id);
      }
    };

    if (space.path && activeRootPath) {
      spaceActions
        .ensureChildSpaceScaffold(activeRootPath, space.path)
        .catch((err) => console.warn("ensure_space_scaffold failed:", err))
        .finally(validateTree);
    } else {
      validateTree();
    }

    logTiming("space.open", startedAt, {
      spaceId: id,
      cachedTree: treeWasLoaded,
      ready: true,
      treeLoaded: isSpaceTreeLoaded(get(), id),
      backgroundValidation: needsTreeValidation,
    });
  },

  clearActiveSpace: () => {
    set({ activeSpaceId: null });
    syncMcpContext(get(), null);
  },

  createSpace: async (parentPath, name, icon, folderName, gitType) => {
    const ws = await spaceActions.createChildSpace({
      parentPath,
      name,
      icon,
      folderName,
      gitType,
    });
    // The list may hold it already: the window follows its own creation.
    set((s) => ({ spaces: upsertSpaceSnapshot(s.spaces, ws) }));
    return ws;
  },

  deleteSpace: async (parentPath, spaceId, deleteFiles) => {
    try {
      await spaceActions.deleteChildSpace(parentPath, spaceId, deleteFiles);
    } catch (error) {
      if (
        error instanceof RuntimeOutcomeUnknownError &&
        isRemoteCopyKey(parentPath)
      )
        await get().loadSpaces(parentPath);
      throw error;
    }
    const { activeSpaceId } = get();
    set((s) => ({
      spaces: s.spaces.filter((w) => w.id !== spaceId),
      ...(activeSpaceId === spaceId ? { activeSpaceId: null } : {}),
      ...removeSpaceTreeState(s, spaceId),
    }));
    if (activeSpaceId === spaceId) {
      syncMcpContext(get(), null);
    }
  },

  reorderSpaces: async (orderedSpaceIds) => {
    const { activeRootPath } = get();
    if (!activeRootPath) return;
    try {
      const spaces = await spaceActions.reorderChildSpaces(
        activeRootPath,
        orderedSpaceIds,
      );
      set({ spaces });
    } catch (error) {
      if (
        error instanceof RuntimeOutcomeUnknownError &&
        isRemoteCopyKey(activeRootPath)
      )
        await get().loadSpaces(activeRootPath);
      throw error;
    }
  },

  patchSpaceMetadata: (spacePath, updates) => {
    set((state) => {
      const isRoot = spacePath === state.activeRootPath;
      return {
        ...(isRoot && updates.name !== undefined
          ? { activeRootName: updates.name }
          : {}),
        ...(isRoot && updates.icon !== undefined
          ? { activeRootIcon: updates.icon }
          : {}),
        rootSpaces: state.rootSpaces.map((space) =>
          space.path === spacePath ? { ...space, ...updates } : space,
        ),
        spaces: state.spaces.map((space) =>
          space.path === spacePath ? { ...space, ...updates } : space,
        ),
      };
    });
  },

  patchSpaceSchemaCapability: (spaceId, hasSchema) => {
    set((state) => ({
      rootSpaces: state.rootSpaces.map((space) =>
        space.id === spaceId ? { ...space, hasSchema } : space,
      ),
      spaces: state.spaces.map((space) =>
        space.id === spaceId ? { ...space, hasSchema } : space,
      ),
    }));
  },

  patchSpaceAppCapability: (spaceId, hasApp) => {
    set((state) => ({
      rootSpaces: state.rootSpaces.map((space) =>
        space.id === spaceId ? { ...space, hasApp } : space,
      ),
      spaces: state.spaces.map((space) =>
        space.id === spaceId ? { ...space, hasApp } : space,
      ),
    }));
  },

  // A project whose config reads again gets its name, icon and spaces
  // without reopening; its spaces are read again in either case.
  recheckSpaceConfigs: async (explicit = false) => {
    if (isContentQuitHeld()) return;
    const { activeRootId, activeRootPath } = get();
    if (!activeRootId || !activeRootPath) return;
    if (get().activeRootDegradedRoute) {
      const opening = getRootOpeningEpoch();
      await enterRoot(
        activeRootId,
        async () => {
          const result = await spaceActions.recheckDegradedRoot(
            activeRootId,
            explicit,
          );
          if (opening !== getRootOpeningEpoch())
            throw new RuntimeCopySupersededError(m.runtime_error_restarted());
          return result;
        },
        { records: false },
      );
      return;
    }
    let projects: SpaceInfo[];
    try {
      projects = await spaceActions.listRootSpaces();
    } catch (err) {
      console.warn("Failed to read project configs again:", err);
      return;
    }
    if (get().activeRootId !== activeRootId) return;
    const project = projects.find((space) => space.id === activeRootId);
    set({
      rootSpaces: projects,
      rootsLoaded: true,
      ...(project && !project.configUnreadable
        ? { activeRootName: project.name, activeRootIcon: project.icon }
        : {}),
    });
    if (project?.configUnreadable) {
      set({ spaces: [], spacesStatus: "unavailable" });
      return;
    }
    await get().loadSpaces(activeRootPath);
  },
}));

async function switchRoot(
  id: string,
  enter: () => ReturnType<typeof spaceActions.openRootProject>,
  options: { records: boolean; beforeEnter?: () => Promise<boolean> },
): Promise<RootEntryResult> {
  const previous = useSpaceStore.getState().activeRootPath;
  if (copySwitchPending || isContentQuitHeld()) return "failed";
  const changingCopy =
    previous !== id && (isRemoteCopyKey(previous) || isRemoteCopyKey(id));
  if (!changingCopy) {
    localOpenings++;
    try {
      if (options.beforeEnter && !(await options.beforeEnter()))
        return "failed";
      return await enterRoot(id, enter, options);
    } finally {
      localOpenings--;
    }
  }
  if (localOpenings) return "failed";

  copySwitchPending = true;
  try {
    if ((await prepareActiveContentDeactivation()) === "blocked")
      return "failed";
    // Explicit linked-copy admission is checked at the actual native opening,
    // after the content owner has finished its asynchronous guard.
    if (options.beforeEnter && !(await options.beforeEnter())) return "failed";
    return await enterRoot(id, enter, options);
  } finally {
    copySwitchPending = false;
  }
}

/**
 * The window enters the project: a project of another window stays there,
 * the active project keeps its tree and content, another one replaces it.
 * Only an opening leaves Home.
 */
async function enterRoot(
  id: string,
  enter: () => ReturnType<typeof spaceActions.openRootProject>,
  { records }: { records: boolean },
): Promise<RootEntryResult> {
  if (isContentQuitHeld()) return "failed";
  const store = useSpaceStore;
  rootEntries++;
  try {
    const result = await enter();
    if (result.kind === "otherWindow") return "otherWindow";
    const { config, project } = result;
    const degraded = result.degradedRoute === true;
    const remote = isRemoteCopyKey(project.path);
    const hostOwned = remote || result.hostOwned === true;
    const previous = store.getState().activeRootPath;
    const projects =
      remote || store.getState().rootsLoaded
        ? store.getState().rootSpaces
        : await store.getState().loadRootSpaces();
    const snapshots = upsertSpaceSnapshot(projects, project);
    const routeChanged = store.getState().activeRootDegradedRoute !== degraded ||
      isHostOwnedProject(previous) !== hostOwned;
    const renewed = remote && getActiveCopySession() !== result.copySession;
    if (
      renewed ||
      routeChanged ||
      store.getState().activeRootId !== id ||
      (records && store.getState().explicitHome)
    )
      rootOpeningEpoch += 1;
    setActiveHostOwnedProject(result.hostOwned ? project.path : undefined);
    setActiveCopySession(result.copySession);
    const leaveHome = records ? { explicitHome: false } : {};
    if (store.getState().activeRootId === id) {
      if (renewed || routeChanged) loadingSpaces++;
      store.setState({
        rootSpaces: snapshots,
        rootsLoaded: store.getState().rootsLoaded,
        activeRootDegradedRoute: degraded,
        ...(result.degradedRoute !== undefined
          ? { activeRootName: config.name, activeRootIcon: config.icon }
          : {}),
        ...(routeChanged ? createEmptyLoadedSpaceTreeState() : {}),
        ...(renewed || routeChanged
          ? {
              spaces: [],
              spacesStatus: project.configUnreadable
                ? "unavailable"
                : "pending",
              isLoadingSpaces: false,
            }
          : {}),
        ...leaveHome,
      });
      if (routeChanged && !degraded) {
        syncMcpContext(store.getState(), null);
        await store.getState().loadTreeChildren(id);
        await store.getState().loadExpandedPaths(id);
      }
      if ((renewed || routeChanged) && !project.configUnreadable)
        await store.getState().loadSpaces(project.path);
      return "opened";
    }
    if (remote || isRemoteCopyKey(previous)) {
      changeActiveContentProject(previous, project.path);
    }
    loadingSpaces++;
    store.setState({
      rootSpaces: snapshots,
      rootsLoaded: store.getState().rootsLoaded,
      activeRootId: id,
      activeRootName: config.name,
      activeRootIcon: config.icon,
      activeRootPath: project.path,
      activeRootDegradedRoute: degraded,
      activeRootLfs: NO_LFS,
      activeSpaceId: null,
      spaces: [],
      spacesStatus: project.configUnreadable ? "unavailable" : "pending",
      isLoadingSpaces: false,
      ...createEmptyLoadedSpaceTreeState(),
      ...leaveHome,
    });
    if (degraded) return "opened";
    syncMcpContext(store.getState(), null);
    // Load the root content tree and spaces.
    // Grant the webview access to this project's `.assets/` via the
    // Tauri asset protocol. Scope is per-app-session and the call is
    // idempotent — safe to repeat on every project open.

    await store.getState().loadTreeChildren(id);
    await store.getState().loadExpandedPaths(id);
    // A config that cannot be read lists no spaces until it reads again.
    if (!project.configUnreadable)
      await store.getState().loadSpaces(project.path);
    return "opened";
  } catch (err) {
    console.error("Failed to open project:", err);
    const failureMessage = spaceActions.projectOpenFailureMessage(err);
    return failureMessage ? { failureMessage } : "failed";
  } finally {
    rootEntries--;
  }
}
