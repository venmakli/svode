import { invokeCommand, NativeChannel } from "@/platform/native/invoke";
import { configRepairRequest } from "./config-repair";
import { desktopCopy, isRemoteCopyKey } from "./copy-address";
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
  addressesActiveCopy,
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

// Until 9.2b, the Desktop adapter supplies the existing active-copy rules.
function addressesActiveCopy(
  operation: string,
  params: Record<string, unknown>,
): boolean {
  // Passive Home reads name a saved copy independently of this window.
  if (operation === "open_project" || operation === "agent_sessions_list_saved")
    return false;
  return (
    ["git_check_availability", "git_agent_rules"].includes(operation) ||
    (operation === "git_close_version_groups" &&
      Array.isArray(params.spacePaths) &&
      params.spacePaths.some(
        (path) => typeof path === "string" && isRemoteCopyKey(path),
      )) ||
    operation.startsWith("terminal_") ||
    operation.startsWith("agent_setup_") ||
    operation.startsWith("agent_default_") ||
    operation.startsWith("agent_custom_") ||
    operation === "agent_adapters_list_identities" ||
    operation.startsWith("agent_runtime_") ||
    operation.startsWith("agent_sessions_") ||
    operation.startsWith("agent_context_") ||
    operation.startsWith("agent_actors_") ||
    operation.startsWith("mcp_") ||
    [
      "get_app_variables",
      "get_secret_store",
      "upsert_app_variable",
      "remove_app_variable",
      "recover_app_variables",
      "set_app_variable_binding",
    ].includes(operation) ||
    Object.values(params).some(
      (value) => typeof value === "string" && isRemoteCopyKey(value),
    )
  );
}
