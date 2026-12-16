import {
  inspectAppManifest as inspectAppManifestDto,
  listenAppManifestChanges as listenAppManifestChangesDto,
  listenAppProcessChanges as listenAppProcessChangesDto,
  listenAppSourceChanges as listenAppSourceChangesDto,
  listenAppVariablesChanged as listenAppVariablesChangedDto,
  revokeAppSource as revokeAppSourceDto,
} from "@/platform/apps/apps-api";
import type {
  AppManifestInspection,
  AppOwner,
} from "../model/types";

export async function inspectAppManifest(
  owner: AppOwner,
): Promise<AppManifestInspection> {
  return inspectAppManifestDto(owner);
}

export function listenAppManifestChanges(
  owner: AppOwner,
  onChange: () => void,
): Promise<() => void> {
  return listenAppManifestChangesDto(owner, onChange);
}

export function listenAppProcessChanges(
  projectPath: string,
  onChange: (ownerDirectory: string) => void,
): Promise<() => void> {
  return listenAppProcessChangesDto(projectPath, onChange);
}

export function listenAppSourceChanges(
  capabilityToken: string,
  onChange: (invalid: boolean) => void,
): Promise<() => void> {
  return listenAppSourceChangesDto(capabilityToken, onChange);
}

export function listenAppVariablesChanged(onChange: () => void) {
  return listenAppVariablesChangedDto(onChange);
}

export function revokeAppSource(capabilityToken: string): Promise<void> {
  return revokeAppSourceDto(capabilityToken);
}


// Prepared App presentation uses one viewer binding independent of process life.
export {
  openLocalAppView,
  refreshLocalAppView,
  controlLocalAppView,
  revokeLocalAppView,
  openLocalAppDirectory,
  openLocalAppBrowser,
  type AppViewRefreshDto as AppViewRefresh,
  type LocalAppViewDto as LocalAppView,
} from "@/platform/apps/apps-api";
