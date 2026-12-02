import * as m from "@/paraglide/messages.js";
import type { SshActiveWorkDto } from "../api/machine-api";

/** The host's exact work inventory. Do not replace the reported list with
 * local sessions or summarize items away before a destructive confirmation. */
export function MachineWorkInventory({ work }: { work: SshActiveWorkDto[] }) {
  if (!work.length)
    return (
      <p className="text-sm text-muted-foreground">
        {m.settings_machines_no_live_work()}
      </p>
    );
  return (
    <ul className="grid gap-2 text-sm min-w-0 list-disc ps-5 max-h-44 overflow-y-auto">
      {work.map((item) => (
        <li key={item.id} className="wrap-break-word">
          {item.kind === "agent_turn" ? (
            <>
              {m.settings_machines_agent_work({ agent: item.agent })}
              <span className="block text-muted-foreground">
                {item.cwd}
                {item.session && (
                  <span className="block">{item.session.sessionId}</span>
                )}
              </span>
            </>
          ) : (
            <>
              {item.operation}
              <span className="block text-muted-foreground">
                {item.address.scope === "host"
                  ? m.settings_machines_host()
                  : item.address.project.projectId}
                {item.address.scope === "space" && item.address.spaceId && (
                  <span className="block">{item.address.spaceId}</span>
                )}
              </span>
            </>
          )}
        </li>
      ))}
    </ul>
  );
}
