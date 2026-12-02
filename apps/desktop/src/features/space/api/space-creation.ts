import * as m from "@/paraglide/messages.js";
import { confirmRuntimeCreation } from "@/features/runtime-connection/recovery";

export function confirmSpaceCreation<T>(
  creation: Promise<T>,
  afterLateConfirmation?: (value: T) => Promise<void>,
): Promise<T> {
  return confirmRuntimeCreation(creation, {
    checking: m.space_creation_checking(),
    confirmed: m.space_creation_confirmed(),
    refused: () => m.space_creation_refused(),
    afterLateConfirmation,
  });
}
