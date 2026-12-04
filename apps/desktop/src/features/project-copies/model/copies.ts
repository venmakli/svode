import type { SpaceInfo } from "@/features/space";
import type {
  CopyGroup,
  ProjectAddress,
  ProjectCopiesCatalog,
} from "@/platform/project-copies/copies-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import * as m from "@/paraglide/messages.js";

export function copyKey(
  address: ProjectAddress,
  localMachineId: string,
): string {
  return address.machineId === localMachineId
    ? address.projectId
    : `svode-remote:${JSON.stringify([address.machineId, address.projectId])}`;
}

export function copyAddress(
  key: string,
  catalog: ProjectCopiesCatalog,
): ProjectAddress | null {
  if (!isRemoteCopyKey(key))
    return { machineId: catalog.localMachineId, projectId: key };
  try {
    const value: unknown = JSON.parse(key.slice("svode-remote:".length));
    if (
      Array.isArray(value) &&
      value.length === 2 &&
      typeof value[0] === "string" &&
      typeof value[1] === "string" &&
      value[0] !== catalog.localMachineId
    )
      return { machineId: value[0], projectId: value[1] };
  } catch {
    /* Only exact root addresses can be linked. */
  }
  return null;
}

export function groupForCopy(
  catalog: ProjectCopiesCatalog | null,
  key: string | null,
): CopyGroup | undefined {
  if (!catalog || !key) return undefined;
  return catalog.groups.find((group) =>
    group.members.some((copy) => copyKey(copy, catalog.localMachineId) === key),
  );
}

export interface CopyChoice {
  address: ProjectAddress;
  key: string;
  machineName: string;
  project?: SpaceInfo;
}
export function copyChoices(
  catalog: ProjectCopiesCatalog,
  group: CopyGroup | undefined,
  activeKey: string,
  projects: readonly SpaceInfo[],
): CopyChoice[] {
  const active = copyAddress(activeKey, catalog);
  return (group?.members ?? (active ? [active] : [])).map((address) => {
    const key = copyKey(address, catalog.localMachineId);
    const project = projects.find((project) => project.id === key);
    return {
      address,
      key,
      project,
      machineName:
        address.machineId === catalog.localMachineId
          ? m.settings_machines_this_computer()
          : (project?.machineName ?? m.runtime_connection_remote_machine()),
    };
  });
}

/** One logical presentation row, still addressed by its exact preferred
 * physical copy. Never fall back because the preferred copy is unavailable. */
export function homeCopyProjects(
  projects: readonly SpaceInfo[],
  catalog: ProjectCopiesCatalog | null,
): SpaceInfo[] {
  if (!catalog) return [...projects];
  const emitted = new Set<string>();
  return projects.flatMap((project) => {
    const group = groupForCopy(catalog, project.id);
    if (!group) return [project];
    if (emitted.has(group.id)) return [];
    emitted.add(group.id);
    const preferred = projects.find(
      (item) => item.id === copyKey(group.home, catalog.localMachineId),
    );
    return preferred ? [preferred] : [];
  });
}

export function logicalProjectKey(
  catalog: ProjectCopiesCatalog | null,
  key: string,
): string {
  const group = groupForCopy(catalog, key);
  return group ? `copy-group:${group.id}` : key;
}
