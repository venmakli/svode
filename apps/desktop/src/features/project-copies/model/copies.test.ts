import { expect, test } from "bun:test";
import type { SpaceInfo } from "@/features/space";
import type { ProjectCopiesCatalog } from "@/platform/project-copies/copies-api";
import {
  copyAddress,
  copyKey,
  groupForCopy,
  homeCopyProjects,
  logicalProjectKey,
} from "./copies";

const local = { machineId: "local", projectId: "same-id" };
const remote = { machineId: "build", projectId: "same-id" };
const fork = { machineId: "other", projectId: "same-id" };
const project = (
  address: typeof local,
  status: SpaceInfo["status"] = "ready",
): SpaceInfo => {
  const key = copyKey(address, local.machineId);
  return {
    id: key,
    name: "Same project name",
    path: key,
    description: "",
    icon: "",
    hasSchema: false,
    hasSpaces: false,
    lastOpened: null,
    status,
    lfsState: "n/a",
  };
};
test("registered addresses resolve exact members, distinct same-id forks and physical defaults", () => {
  const catalog: ProjectCopiesCatalog = {
    localMachineId: local.machineId,
    groups: [{ id: "group", members: [remote, local], home: local }],
  };
  const physical = [project(remote), project(fork), project(local)];
  expect(physical.map((item) => copyAddress(item.id, catalog))).toEqual([
    remote,
    fork,
    local,
  ]);
  expect(groupForCopy(catalog, physical[0].id)?.id).toBe("group");
  expect(groupForCopy(catalog, physical[1].id)).toBeUndefined();
  expect(logicalProjectKey(catalog, physical[0].id)).toBe(
    logicalProjectKey(catalog, physical[2].id),
  );
  expect(homeCopyProjects(physical, catalog)).toEqual([
    physical[2],
    physical[1],
  ]);
  catalog.groups[0].home = remote;
  expect(homeCopyProjects(physical, catalog)).toEqual([
    physical[0],
    physical[1],
  ]);
  expect(
    homeCopyProjects(
      [project(remote, "missing"), physical[2], physical[1]],
      catalog,
    ),
  ).toEqual([project(remote, "missing"), physical[1]]);
  expect(homeCopyProjects([physical[1], physical[2]], catalog)).toEqual([
    physical[1],
  ]);
  expect(physical).toHaveLength(3);
  catalog.groups = [];
  expect(homeCopyProjects(physical, catalog)).toEqual(physical);
});
