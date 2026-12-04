import {
  listenFileChanged,
  listenFileCreated,
  listenFileDeleted,
  type FileEventDto,
} from "@/platform/filesystem/file-events-api";
import { invokeCommand } from "@/platform/native/invoke";
import { listen } from "@/platform/native/events";
import { listenCurrentAppWindowEvent } from "@/platform/native/window";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import { invokeRuntime } from "@/platform/runtime/client";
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

export function inspectAppManifest(
  owner: AppOwnerDto,
): Promise<AppManifestInspectionDto> {
  return invokeRuntime<AppManifestInspectionDto>(
    isRemoteCopyKey(owner.projectPath)
      ? "app_manifest_metadata"
      : "app_manifest_inspect",
    backendOwner(owner),
  );
}

export function controlAppProcess(
  owner: AppOwnerDto,
  action: AppProcessControlActionDto,
): Promise<AppManifestInspectionDto> {
  return invokeCommand("app_process_control", {
    ...backendOwner(owner),
    action,
  });
}

export function revokeAppSource(capabilityToken: string): Promise<void> {
  return invokeCommand("app_source_revoke", { capabilityToken });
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
  onChange: () => void,
): Promise<() => void> {
  return listen<{ capabilityToken: string }>("app:source-changed", (event) => {
    if (event.payload.capabilityToken === capabilityToken) onChange();
  });
}

interface AppProcessChangedDto {
  projectPath: string;
  ownerDirectory: string;
}

// A process change made outside this surface, such as by an agent through MCP.
export function listenAppProcessChanges(
  projectPath: string,
  onChange: (ownerDirectory: string) => void,
): Promise<() => void> {
  return listenCurrentAppWindowEvent<AppProcessChangedDto>(
    "app-process:changed",
    (event) => {
      if (event.projectPath === projectPath) onChange(event.ownerDirectory);
    },
  );
}
