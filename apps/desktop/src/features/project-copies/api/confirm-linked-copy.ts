import { readProjectCopies } from "@/platform/project-copies/copies-api";
import { copyKey, groupForCopy } from "../model/copies";

/** Fresh canonical membership, checked after navigation guards and before
 * opening; a removed or re-created association retires the old choice. */
export async function confirmLinkedCopy(
  groupId: string,
  origin: string,
  target: string,
): Promise<boolean> {
  const catalog = await readProjectCopies();
  const group = groupForCopy(catalog, origin);
  return (
    group?.id === groupId &&
    group.members.some(
      (copy) => copyKey(copy, catalog.localMachineId) === target,
    )
  );
}
