import {
  listenFileSignal,
  listenScopedSignal,
  listenSpaceWatchSignal,
  trackSpacePreparation,
  updateSpaceWatch,
} from "@/platform/runtime/signals";
import type { VariableSourceDto } from "@/platform/settings/app-variables-api";
import { invokeCommand } from "@/platform/native/invoke";
import {
  isHostOwnedProject,
  isRemoteCopyKey,
} from "@/platform/runtime/copy-address";
import {
  invokeHome,
  openHomeStream,
  invokeRuntime,
  openRuntimeStream,
  removeRemoteProject,
  retryLocalHomeRuntime,
  recheckLocalProjectConfiguration,
} from "@/platform/runtime/client";
import type { CloneProgressDto } from "@/platform/git/git-types";
import { listenCurrentAppWindowEvent } from "@/platform/native/window";
import { listen, type UnlistenFn } from "@/platform/native/events";
import type {
  AssetsS3ConfigDto,
  AssetsStrategyDto,
  BinaryRoutingConfigDto,
  EffectiveAssetsConfigDto,
  LfsPolicyDiagnosticDto,
  LfsStateChangedEventDto,
  LfsRemoteDiagnosticDto,
  LfsStateDto,
  LfsStatusSnapshotDto,
  EnterProjectResultDto,
  ProjectWindowRequestDto,
  SpaceDirtyEventDto,
  SpaceFileEventDto,
  SpaceConfigDto,
  SpaceGitTypeDto,
  SpaceInfoDto,
  WindowOpenIntentDto,
} from "./space-types";

export interface SpacePoolInputDto extends Record<string, unknown> {
  projectPath: string;
  spaceId: string | null;
}

export interface S3SecretBindingsDto {
  accessKey: VariableSourceDto;
  secretKey: VariableSourceDto;
}

export interface S3BindingStateDto {
  bindings: S3SecretBindingsDto | null;
  ready: boolean;
  error: string | null;
}

export interface CheckS3BindingsInputDto extends SpacePoolInputDto {
  target: AssetsS3ConfigDto;
  bindings: S3SecretBindingsDto;
}

export interface SetAssetsStrategyInputDto extends SpacePoolInputDto {
  strategy: AssetsStrategyDto;
  binaryRouting: BinaryRoutingConfigDto;
  s3Config: AssetsS3ConfigDto | null;
  s3Bindings: S3SecretBindingsDto | null;
}

export type StrategyWarningCodeDto =
  | "foreign-lfs-config"
  | "lfs-policy-mismatch"
  | "lfs-policy-check-failed"
  | "lfs-install-failed"
  | "lfs-agent-setup-failed"
  | "lfs-agent-teardown-failed"
  | "lfs-agent-config-cleanup-failed"
  | "commit-skipped-changed-files";

export interface StrategyWarningDto {
  code: StrategyWarningCodeDto;
  detail?: string;
}

export interface SetAssetsStrategyResultDto {
  warnings: StrategyWarningDto[];
}

export type SpaceFileEventName =
  | "file:created"
  | "file:changed"
  | "file:deleted";

export function listProjects(): Promise<SpaceInfoDto[]> {
  return invokeHome<SpaceInfoDto[]>("list_projects");
}

export function retryHomeConnection(): Promise<void> {
  return retryLocalHomeRuntime();
}

export function recheckProjectConfiguration(
  id: string,
  explicit: boolean,
): Promise<EnterProjectResultDto> {
  return recheckLocalProjectConfiguration(id, explicit);
}

export function openProject(id: string): Promise<EnterProjectResultDto> {
  return invokeHome<EnterProjectResultDto>("open_project", { id });
}

export function openProjectWindow(projectId: string): Promise<void> {
  return invokeCommand<void>("open_project_window", { projectId });
}

export function newProjectWindow(): Promise<void> {
  return invokeCommand<void>("new_project_window");
}

export function getWindowOpenIntent(): Promise<WindowOpenIntentDto> {
  return invokeCommand<WindowOpenIntentDto>("get_window_open_intent");
}

export function showHomeInCurrentWindow(): Promise<void> {
  return invokeCommand<void>("show_home_in_current_window");
}

/**
 * Makes the project the active project of the Home window; a project bound
 * to another window gets `request` there instead.
 */
export function activateHomeProject(
  id: string,
  request: ProjectWindowRequestDto,
): Promise<EnterProjectResultDto> {
  return invokeHome<EnterProjectResultDto>("activate_home_project", {
    id,
    request,
  });
}

/**
 * Hands `request` to the window of a project another window has; false when
 * no other window has it. This window is not bound to the project either way.
 */
export function sendProjectWindowRequest(
  projectId: string,
  request: ProjectWindowRequestDto,
): Promise<boolean> {
  return invokeCommand<boolean>("send_project_window_request", {
    projectId,
    request,
  });
}

/** Projects bound to other windows than this one. */
export function listProjectsInOtherWindows(): Promise<string[]> {
  return invokeCommand<string[]>("list_projects_in_other_windows");
}

/** The list of projects of the device changed on disk. */
export type ProjectListChange =
  | { kind: "changed" }
  | { kind: "removed"; id: string }
  | { kind: "unbound"; ids: string[] };
export function listenProjectListChanged(
  handler: (change: ProjectListChange) => void,
): Promise<UnlistenFn> {
  return listenScopedSignal({ kind: "host" }, (signal) => {
    if (signal.name === "projects:changed") handler({ kind: "changed" });
    if (signal.name === "projects:saved-copy-removed")
      handler({ kind: "removed", id: signal.payload.projectId });
    if (signal.name === "projects:machine-unbound")
      handler({ kind: "unbound", ids: signal.payload.projectIds });
  });
}

export function listenProjectWindowsChanged(
  handler: () => void,
): Promise<UnlistenFn> {
  return listen("app-windows:projects-changed", () => handler());
}

/** Requests another window hands to the window of its project. */
export function listenProjectWindowRequest(
  handler: (request: ProjectWindowRequestDto) => void,
): Promise<UnlistenFn> {
  return listenCurrentAppWindowEvent<ProjectWindowRequestDto>(
    "app-windows:project-request",
    handler,
  );
}

export interface CreateProjectInput {
  name: string;
  icon: string;
  description?: string;
  path: string;
}

export function createProject(
  input: CreateProjectInput,
): Promise<SpaceInfoDto> {
  return invokeHome<SpaceInfoDto>(
    "create_project",
    { ...input },
    "provisioning",
  );
}

export function openProjectFolder(path: string): Promise<SpaceInfoDto> {
  return invokeHome<SpaceInfoDto>("open_project_folder", { path });
}

export function cloneProject(
  url: string,
  targetPath: string,
  onProgress: (progress: CloneProgressDto) => void,
): Promise<SpaceInfoDto> {
  return openHomeStream(
    "project_clone",
    { url, targetPath },
    onProgress,
    "provisioning",
  );
}

export function deleteProject(
  id: string,
  deleteFiles?: boolean,
  checkOnly = false,
): Promise<void> {
  if (isRemoteCopyKey(id))
    return removeRemoteProject(id, deleteFiles ?? false, checkOnly);
  return invokeHome<void>("delete_project", { id, deleteFiles });
}

export function listSpaces(spacePath: string): Promise<SpaceInfoDto[]> {
  return invokeRuntime<SpaceInfoDto[]>("list_spaces", { spacePath });
}

export function getSpaceConfig(spacePath: string): Promise<SpaceConfigDto> {
  return invokeRuntime<SpaceConfigDto>("get_space_config", { spacePath });
}

export function saveSpaceConfig(
  spacePath: string,
  configData: SpaceConfigDto,
  projectPath?: string | null,
): Promise<void> {
  return invokeRuntime<void>("save_space_config", {
    spacePath,
    configData,
    projectPath,
  });
}

export function reorderSpaces(
  projectPath: string,
  orderedSpaceIds: string[],
): Promise<SpaceInfoDto[]> {
  return invokeRuntime<SpaceInfoDto[]>("reorder_spaces", {
    projectPath,
    orderedSpaceIds,
  });
}

export function ensureSpaceScaffold(
  projectPath: string,
  spacePath: string,
): Promise<void> {
  const preparation = invokeRuntime<void>("ensure_space_scaffold", {
    projectPath,
    spacePath,
  });
  if (isHostOwnedProject(projectPath) && !isRemoteCopyKey(projectPath)) {
    trackSpacePreparation(projectPath, spacePath, preparation);
  }
  return preparation;
}

export function countLocalFiles(input: SpacePoolInputDto): Promise<number> {
  return invokeRuntime<number>("count_local_files", input);
}

export function getS3Bindings(
  input: SpacePoolInputDto,
): Promise<S3BindingStateDto> {
  return invokeRuntime("get_s3_bindings", input);
}

export function hasS3Credentials(input: SpacePoolInputDto): Promise<boolean> {
  return invokeRuntime<boolean>("has_s3_credentials", input);
}

export function getAssetsConfig(
  input: SpacePoolInputDto,
): Promise<EffectiveAssetsConfigDto> {
  return invokeRuntime<EffectiveAssetsConfigDto>("get_assets_config", input);
}

export function checkS3Bindings(
  input: CheckS3BindingsInputDto,
): Promise<boolean> {
  return invokeRuntime<boolean>("check_s3_bindings", input);
}

export function applyAssetsStrategy(
  input: SetAssetsStrategyInputDto,
): Promise<SetAssetsStrategyResultDto> {
  return invokeRuntime<SetAssetsStrategyResultDto>(
    "set_assets_strategy",
    input,
  );
}

export function getLfsStatus(
  input: SpacePoolInputDto,
): Promise<LfsStatusSnapshotDto> {
  return invokeRuntime<LfsStatusSnapshotDto>("get_lfs_status", input);
}

export function diagnoseLfsRemote(
  input: SpacePoolInputDto,
): Promise<LfsRemoteDiagnosticDto> {
  return invokeRuntime<LfsRemoteDiagnosticDto>("diagnose_lfs_remote", input);
}

export function diagnoseLfsPolicy(
  input: SpacePoolInputDto,
): Promise<LfsPolicyDiagnosticDto> {
  return invokeRuntime<LfsPolicyDiagnosticDto>("diagnose_lfs_policy", input);
}

export function repairLfs(input: SpacePoolInputDto): Promise<LfsStateDto> {
  return invokeRuntime<LfsStateDto>("repair_lfs", input);
}

/**
 * Publish the send queues of the repositories of an open project as
 * `space:lfs_state_changed`, for the files a previous run left unsent.
 */
export function refreshLfsUnsent(projectPath: string): Promise<void> {
  return invokeRuntime<void>("refresh_lfs_unsent", { projectPath });
}

export function listenLfsStateChanged(
  project: string,
  handler: (payload: LfsStateChangedEventDto) => void,
  onRefresh?: () => void,
): Promise<UnlistenFn> {
  return listenScopedSignal({ kind: "project", project }, (signal) => {
    if (
      signal.name === "runtime:refresh" &&
      signal.payload.projectPath === project
    )
      onRefresh?.();
    if (
      signal.name === "space:lfs_state_changed" &&
      signal.payload.projectPath === project
    )
      handler(signal.payload);
  });
}

export interface CreateSpaceInput {
  parentPath: string;
  name: string;
  icon: string;
  folderName: string;
  gitType: SpaceGitTypeDto;
}

export function createSpace(input: CreateSpaceInput): Promise<SpaceInfoDto> {
  return invokeRuntime<SpaceInfoDto>("create_space", { ...input });
}

export function deleteSpace(
  parentPath: string,
  spaceId: string,
  deleteFiles?: boolean,
): Promise<void> {
  return invokeRuntime<void>("delete_space", {
    parentPath,
    spaceId,
    deleteFiles,
  });
}

export function cloneMissingSpace(
  projectPath: string,
  spaceId: string,
  onProgress?: (progress: CloneProgressDto) => void,
): Promise<void> {
  const input = { projectPath, spaceId };
  return onProgress
    ? openRuntimeStream("clone_missing_space", input, onProgress)
    : invokeRuntime("clone_missing_space", input);
}

export interface CloneSpaceInput {
  url: string;
  targetPath: string;
  projectPath: string;
  gitType: SpaceGitTypeDto;
}

export function cloneSpace(
  input: CloneSpaceInput,
  onProgress: (progress: CloneProgressDto) => void,
): Promise<void> {
  return openRuntimeStream("git_clone_space", { ...input }, onProgress);
}

export interface RegisterClonedSpaceInput {
  parentPath: string;
  folderName: string;
  fallbackName: string;
  fallbackIcon: string;
  url: string;
  gitType: SpaceGitTypeDto;
}

export function registerClonedSpace(
  input: RegisterClonedSpaceInput,
): Promise<void> {
  return invokeRuntime<void>("register_cloned_space", { ...input });
}

export function removeMissingSpace(
  projectPath: string,
  spaceId: string,
): Promise<void> {
  return invokeRuntime<void>("remove_missing_space", { projectPath, spaceId });
}

export function watchSpace(space: string): Promise<void> {
  return updateSpaceWatch(space, true);
}

export function unwatchSpace(space: string): Promise<void> {
  return updateSpaceWatch(space, false);
}

export function listenSpaceFileEvent(
  eventName: SpaceFileEventName,
  handler: (event: { payload: SpaceFileEventDto }) => void,
): Promise<UnlistenFn> {
  return listenFileSignal(eventName, (payload) => handler({ payload }));
}

export function listenSpaceDirty(
  handler: (event: { payload: SpaceDirtyEventDto }) => void,
  space?: string,
): Promise<UnlistenFn> {
  return listenSpaceWatchSignal((signal) => {
    if (
      signal.name === "space:dirty" &&
      (!space || signal.payload.space === space)
    )
      handler({ payload: signal.payload });
  }, space);
}

export function reindexProject(projectPath: string): Promise<void> {
  return invokeRuntime<void>("reindex_project", { projectPath });
}

export function countBrokenLinks(projectPath: string): Promise<number> {
  return invokeRuntime<number>("count_broken_links", { projectPath });
}
