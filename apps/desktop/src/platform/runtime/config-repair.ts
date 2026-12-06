// The explicit Resolve sheet owns one degraded-opening lease. This is a
// routing hint only; the native side and host enforce exact registration,
// epoch and the one-file operation scope on every call.
import { invokeCommand } from "@/platform/native/invoke";

const CONFIG_PATH = ".svode/config.json";
export interface ConfigRepairOpening {
  projectPath: string;
  token: string;
}
let active: ConfigRepairOpening | undefined;

export async function beginConfigRepair(
  projectPath: string,
  projectId: string,
): Promise<ConfigRepairOpening> {
  const token = await invokeCommand<string>("begin_degraded_config_repair", {
    projectPath,
    projectId,
  });
  return { projectPath, token };
}

export function activateConfigRepair(opening: ConfigRepairOpening): void {
  active = opening;
}

export function endConfigRepair(opening: ConfigRepairOpening): void {
  if (active === opening) active = undefined;
  void invokeCommand("end_degraded_config_repair", {
    token: opening.token,
  }).catch(() => undefined);
}

export function configRepairRequest(
  operation: string,
  params: Record<string, unknown>,
): { token: string; action: Record<string, unknown> } | undefined {
  if (!active || params.spacePath !== active.projectPath) return undefined;
  let action: Record<string, unknown> | undefined;
  const exact = params.path === CONFIG_PATH;
  const scope = params.scope as { kind?: unknown; path?: unknown } | undefined;
  const fileScope = scope?.kind === "file" && scope.path === CONFIG_PATH;
  switch (operation) {
    case "git_status":
      action = { kind: "status" };
      break;
    case "git_conflict_kinds":
      action = { kind: "conflict_kinds" };
      break;
    case "git_conflict_file":
      if (exact) action = { kind: "conflict_file" };
      break;
    case "git_working_tree_item":
      if (exact && fileScope)
        action = { kind: "working_item", generation: params.generation };
      break;
    case "git_inspection_stats":
      if (
        fileScope &&
        Array.isArray(params.paths) &&
        params.paths.length === 1 &&
        params.paths[0] === CONFIG_PATH
      )
        action = { kind: "inspection_stats", generation: params.generation };
      break;
    case "git_resolve_conflict_file":
      if (exact) action = { kind: "resolve", resolution: params.resolution };
      break;
  }
  return action ? { token: active.token, action } : undefined;
}
