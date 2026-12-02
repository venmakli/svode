import { invokeRuntime } from "@/platform/runtime/client";
import {
  listenScopedSignal,
  listenRuntimeSpaceRefresh,
} from "@/platform/runtime/signals";

export interface PersonalViewAddress {
  space: string;
  projectPath?: string | null;
  collectionPath: string;
  viewName: string;
}

export type PersonalViewSnapshot<T> =
  | { owner: "client" }
  | { owner: "participant"; state: T | null };

export function readPersonalView<T>(address: PersonalViewAddress) {
  return invokeRuntime<PersonalViewSnapshot<T>>("personal_view_read", {
    ...address,
  });
}

export function writePersonalView<T>(
  address: PersonalViewAddress,
  state: T | null,
) {
  return invokeRuntime<PersonalViewSnapshot<T>>("personal_view_write", {
    ...address,
    state,
  });
}

export async function listenPersonalViewChanges(
  address: PersonalViewAddress,
  refresh: () => void,
) {
  const stops: Array<() => void> = [];
  try {
    if (address.projectPath) {
      stops.push(
        await listenScopedSignal(
          { kind: "project", project: address.projectPath },
          (signal) => {
            if (
              signal.name === "personal-view:changed" &&
              signal.payload.projectPath === address.projectPath
            )
              refresh();
          },
        ),
      );
    }
    stops.push(await listenRuntimeSpaceRefresh(address.space, refresh));
    return () => stops.forEach((stop) => stop());
  } catch (error) {
    stops.forEach((stop) => stop());
    throw error;
  }
}
