import { createCalls } from "./client";
import { createConnection } from "./connection";
import { createCopyAddress, type CopyAddress } from "./copy-address";
import { createSignals } from "./signals";
import type { DeviceCommands, RuntimeClient } from "./transport";

export { createCopyAddress };
export type { DeviceCommands, RuntimeClient };
export type { Delivery } from "./transport";
export {
  LocalHomeConnectionError,
  RemoteRuntimeActionError,
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
  RuntimeCreationNeedsCheck,
  RuntimeCreationRunning,
  RuntimeOutcomeUnknownError,
  remoteActionFailureMessage,
} from "./client";

export function createRuntimeProjection(
  client: RuntimeClient,
  device: DeviceCommands,
  copy: CopyAddress,
) {
  const calls = createCalls(client, device, copy);
  return {
    ...calls,
    ...createConnection(client, copy),
    ...createSignals(client, copy, calls.invokeRuntime),
  };
}

export type RuntimeProjection = ReturnType<typeof createRuntimeProjection>;
