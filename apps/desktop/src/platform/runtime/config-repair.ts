// The explicit Resolve sheet owns one degraded-opening lease. This is a
// routing hint only; the native side and host enforce exact registration,
// epoch and the one-file operation scope on every call.
import { invokeCommand } from "@/platform/native/invoke";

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
) {
  if (
    !active ||
    params.spacePath !== active.projectPath ||
    !operation.startsWith("git_")
  )
    return undefined;
  // Never fall through to ordinary Git when this opening refuses an action.
  return { token: active.token, operation, params };
}
