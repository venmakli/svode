import { confirmRuntimeCreation } from "@/features/runtime-connection/recovery";
import * as m from "@/paraglide/messages.js";

export function confirmCollectionCreation<T>(creation: Promise<T>): Promise<T> {
  return confirmRuntimeCreation(creation, {
    checking: m.collection_creation_checking(),
    confirmed: m.collection_creation_confirmed(),
    refused: () => m.collection_creation_refused(),
  });
}
