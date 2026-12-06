import {
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
  type FileEventDto,
} from "@/platform/filesystem/file-events-api";
import { invokeCommand } from "@/platform/native/invoke";
import {
  openWebViewport,
  revokeWebViewport,
  listenWebSourceChanged,
} from "@/platform/content-source/web-source-api";
import { isHostOwnedProject, isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  listenRuntimeSpaceRefresh,
  listenScopedSignal,
} from "@/platform/runtime/signals";
import {
  invokeRuntime,
  invokeWebViewport,
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
export { listenAppVariablesChanged } from "@/platform/settings/app-variables-api";
import type {
  VariableOwnerDto,
  VariablesProblemDto,
} from "@/platform/settings/app-variables-api";

export interface AppOwnerDto {
  projectPath: string;
  spaceId: string | null;
  spacePath: string;
  ownerPath: string;
}

export interface AppManifestDiagnosticDto {
  code: string;
  path: string;
  message: string;
}

export type AppRuntimeTypeDto = "static" | "process" | "url";
export type AppProcessPhaseDto = "setup" | "starting" | "waiting_for_url";
export type AppProcessControlActionDto =
  | "retry"
  | "restart"
  | "stop"
  | "rerun_setup";

export interface AppProcessLogsDto {
  stdout: string;
  stderr: string;
}

export interface AppProcessDetailsDto {
  managed: boolean;
  hasSetup: boolean;
  logs: AppProcessLogsDto;
}

export interface MissingAppVariableDto {
  referenceName: string;
  entryName: string;
}

// Why a process App cannot read its Variables; the backend always names the owner.
export interface AppVariablesProblemDto extends Omit<
  VariablesProblemDto,
  "owner"
> {
  owner: VariableOwnerDto;
}

export type AppManifestInspectionDto =
  | { status: "missing"; ownerDirectory: string }
  | {
      status: "metadata";
      ownerDirectory: string;
      runtimeType: AppRuntimeTypeDto;
      refreshError?: string;
    }
  | {
      status: "invalid";
      ownerDirectory: string;
      diagnostics: AppManifestDiagnosticDto[];
    }
  | {
      status: "ready";
      ownerDirectory: string;
      runtimeType: Exclude<AppRuntimeTypeDto, "process">;
      viewportUrl: string;
      capabilityToken?: string;
      process?: never;
    }
  | {
      status: "ready";
      ownerDirectory: string;
      runtimeType: "process";
      viewportUrl: string;
      capabilityToken?: never;
      process: AppProcessDetailsDto;
    }
  | {
      status: "launching";
      ownerDirectory: string;
      runtimeType: "process";
      phase: AppProcessPhaseDto;
      browserUrl: string;
      process: AppProcessDetailsDto;
    }
  | {
      status: "unavailable";
      ownerDirectory: string;
      runtimeType: Exclude<AppRuntimeTypeDto, "process">;
      reason: string;
      browserUrl?: string;
      process?: never;
    }
  | {
      status: "unavailable";
      ownerDirectory: string;
      runtimeType: "process";
      reason: string;
      browserUrl?: string;
      process: AppProcessDetailsDto;
      missingVariables?: MissingAppVariableDto[];
      variablesProblem?: AppVariablesProblemDto;
    };

function backendSpaceId(owner: AppOwnerDto): string | null {
  return owner.projectPath === owner.spacePath ? null : owner.spaceId;
}

function backendOwner(owner: AppOwnerDto) {
  return {
    projectPath: owner.projectPath,
    spaceId: backendSpaceId(owner),
    ownerPath: owner.ownerPath,
  };
}

export async function inspectAppManifest(
  owner: AppOwnerDto,
): Promise<AppManifestInspectionDto> {
  if (isHostOwnedProject(owner.projectPath) && !isRemoteCopyKey(owner.projectPath))
    throw new RuntimeCapabilityUnavailableError("Prepared App view requires an admitted viewer");
  if (!isRemoteCopyKey(owner.projectPath))
    return invokeRuntime<AppManifestInspectionDto>(
      "app_manifest_inspect",
      backendOwner(owner),
    );
  const metadata = await invokeRuntime<AppManifestInspectionDto>(
    "app_manifest_metadata",
    backendOwner(owner),
  );
  if (metadata.status !== "metadata" || metadata.runtimeType !== "static")
    return metadata;
  try {
    const viewport = await openWebViewport(
      {
        kind: "project",
        profile: "static_app",
        projectPath: owner.projectPath,
        spaceId: backendSpaceId(owner),
        targetPath: owner.ownerPath,
      },
      "light",
    );
    return {
      status: "ready",
      runtimeType: "static",
      ownerDirectory: metadata.ownerDirectory,
      viewportUrl: viewport.viewportUrl,
      capabilityToken: viewport.capabilityToken,
    };
  } catch (error) {
    if (
      error instanceof RemoteRuntimeActionError ||
      error instanceof RuntimeCapabilityUnavailableError
    )
      return { ...metadata, refreshError: error.message };
    const kind =
      typeof error === "object" && error !== null && "kind" in error
        ? error.kind
        : null;
    if (
      typeof kind === "string" &&
      [
        "static_public_root_unavailable",
        "static_entry_unavailable",
        "static_manifest_unavailable",
      ].includes(kind)
    )
      return {
        status: "unavailable",
        runtimeType: "static",
        ownerDirectory: metadata.ownerDirectory,
        reason: kind,
      };
    throw error;
  }
}

export function controlAppProcess(
  owner: AppOwnerDto,
  action: AppProcessControlActionDto,
): Promise<AppManifestInspectionDto> {
  if (isHostOwnedProject(owner.projectPath) && !isRemoteCopyKey(owner.projectPath))
    return Promise.reject(new RuntimeCapabilityUnavailableError("Prepared App view requires an admitted viewer"));
  return invokeRuntime("app_process_control", {
    ...backendOwner(owner),
    action,
  });
}

/** The local App opening fixes its Host/channel/owner. All subsequent
 * readback, controls and explicit native actions address that lease only. */
export type AppViewRefreshDto = "status" | "reconcile" | "retry_opening";
export interface LocalAppViewDto {
  viewerToken: string;
  inspection: AppManifestInspectionDto;
}

export function openLocalAppView(owner: AppOwnerDto, opening: boolean): Promise<LocalAppViewDto> {
  return invokeWebViewport({ type: "open_local_app_view", target: backendOwner(owner), opening }, owner.projectPath);
}
export function refreshLocalAppView(viewerToken: string, mode: AppViewRefreshDto): Promise<AppManifestInspectionDto> {
  return invokeWebViewport({ type: "refresh_local_app_view", viewerToken, mode });
}
export function controlLocalAppView(viewerToken: string, action: AppProcessControlActionDto): Promise<AppManifestInspectionDto> {
  return invokeWebViewport({ type: "control_local_app_view", viewerToken, action });
}
export function revokeLocalAppView(viewerToken: string): Promise<void> {
  return invokeWebViewport({ type: "revoke_local_app_view", viewerToken });
}
export function openLocalAppDirectory(viewerToken: string): Promise<void> {
  return invokeWebViewport({ type: "open_local_app_directory", viewerToken });
}
export function openLocalAppBrowser(viewerToken: string, expectedUrl: string): Promise<void> {
  return invokeWebViewport({ type: "open_local_app_browser", viewerToken, expectedUrl });
}

export function revokeAppSource(capabilityToken: string): Promise<void> {
  return revokeWebViewport(capabilityToken);
}

export function openAppOwnerDirectory(owner: AppOwnerDto): Promise<void> {
  return invokeCommand("app_open_owner_directory", backendOwner(owner));
}

export function openAppUrlInBrowser(url: string): Promise<void> {
  return invokeCommand("app_open_browser", { url });
}

export function listenAppManifestChanges(
  owner: AppOwnerDto,
  onChange: () => void,
): Promise<() => void> {
  const manifestPath =
    owner.ownerPath === "." ? "app.yaml" : `${owner.ownerPath}/app.yaml`;
  const handleEvent = (event: FileEventDto) => {
    if (event.space && event.space !== owner.spacePath) return;
    if (event.kind !== "app" || event.path !== manifestPath) return;
    onChange();
  };

  return Promise.all([
    listenFileCreated(handleEvent, owner.spacePath),
    listenFileChanged(handleEvent, owner.spacePath),
    listenFileDeleted(handleEvent, owner.spacePath),
    listenRuntimeSpaceRefresh(owner.spacePath, onChange),
  ]).then((unlisteners) => () => {
    for (const unlisten of unlisteners) unlisten();
  });
}

// A file of the static App source behind `capabilityToken` changed.
export function listenAppSourceChanges(
  capabilityToken: string,
  onChange: (invalid: boolean) => void,
): Promise<() => void> {
  return listenWebSourceChanged(capabilityToken, onChange);
}

// A process change made outside this surface, such as by an agent through MCP.
export function listenAppProcessChanges(
  projectPath: string,
  onChange: (ownerDirectory: string) => void,
): Promise<() => void> {
  return listenScopedSignal(
    { kind: "project", project: projectPath },
    (signal) => {
      if (
        signal.name === "app-process:changed" &&
        signal.payload.projectPath === projectPath
      ) {
        onChange(signal.payload.ownerDirectory);
      }
    },
  );
}
