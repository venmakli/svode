import * as m from "@/paraglide/messages.js";
import { confirmRuntimeCreation } from "@/features/runtime-connection/recovery";
import { takenNameMessage } from "./taken-name-error";

export { RuntimeCreationUnconfirmed as PageCreationUnconfirmed } from "@/features/runtime-connection/recovery";

export function confirmPageCreation<T>(creation: Promise<T>): Promise<T> {
  return confirmRuntimeCreation(creation, {
    checking: m.runtime_creation_checking(),
    confirmed: m.toast_page_created(),
    refused: (issue) =>
      takenNameMessage(issue, null) ?? m.runtime_creation_check_refused(),
  });
}
