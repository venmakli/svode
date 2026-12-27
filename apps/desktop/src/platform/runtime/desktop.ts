import { invokeCommand, NativeChannel } from "@/platform/native/invoke";
import { configRepairRequest } from "./config-repair";
import { desktopCopy } from "./copy-address";
import {
  createRuntimeProjection,
  type Delivery,
  type DeviceCommands,
  type RuntimeClient,
  type RuntimeProjection,
} from "./projection";

const client: RuntimeClient = {
  request<Result, Message>(
    request: Record<string, unknown>,
    delivery: Delivery<Message> = {},
  ) {
    const { onMessage, ...context } = delivery;
    return invokeCommand<Result>("runtime_request", {
      request,
      ...context,
      ...(onMessage ? { channel: new NativeChannel<Message>(onMessage) } : {}),
    });
  },
};

const device: DeviceCommands = {
  invoke: (command, params) => invokeCommand(command, params),
  importVirtual: (bytes, metadata) =>
    invokeCommand("attachments_import_virtual_file", bytes, {
      headers: {
        "x-svode-import-metadata": encodeURIComponent(JSON.stringify(metadata)),
      },
    }),
  repairRequest(operation, params) {
    const repair = configRepairRequest(operation, params);
    return repair
      ? () => invokeCommand("degraded_config_repair_call", repair)
      : undefined;
  },
};

const projections = new WeakMap<
  ReturnType<typeof desktopCopy>,
  RuntimeProjection
>();

export function desktopRuntime(): RuntimeProjection {
  const copy = desktopCopy();
  let projection = projections.get(copy);
  if (!projection) {
    projection = createRuntimeProjection(client, device, copy);
    projections.set(copy, projection);
  }
  return projection;
}
