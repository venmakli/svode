import { invokeCommand } from "@/platform/native/invoke";

/** Exact registration identity, not a filesystem path or a group id. */
export interface ProjectAddress {
  machineId: string;
  projectId: string;
}
export interface CopyGroup {
  id: string;
  members: ProjectAddress[];
  admissions?:{address:ProjectAddress;token:string}[];
  home: ProjectAddress;
}
export interface ProjectCopiesCatalog {
  localMachineId: string;
  groups: CopyGroup[];
}
export type CopyMutation = {
  kind: "link" | "unlink" | "setHome";
  copy: ProjectAddress;
};
export function readProjectCopies(): Promise<ProjectCopiesCatalog> {
  return invokeCommand("linked_project_copies");
}
export function updateProjectCopies(
  origin: ProjectAddress,
  mutation: CopyMutation,
): Promise<ProjectCopiesCatalog> {
  return invokeCommand("update_linked_project_copies", { origin, mutation });
}
