import { useState } from "react";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import { Alert, AlertDescription } from "@/components/ui/alert";
import * as m from "@/paraglide/messages.js";
import { useAgentAdapterDictionary } from "@/features/agent-adapters";
import { useAgentSetups } from "../hooks/use-agent-setups";
import { useCustomAgents } from "../hooks/use-custom-agents";
import { useMcpIntegrations } from "../hooks/use-mcp-integrations";
import { agentFound } from "../model/agent-row";
import { AgentsGroup } from "./agents-group";
import { ProvidersRuntimeGroup } from "./providers-runtime-group";
import { SvodeIntegrationGroup } from "./svode-integration-group";
import { SvodeToolsDialog } from "./svode-tools-dialog";

/**
 * The agents, then what of Svode is installed for them, then the runtime of
 * the machine. The page keeps one list of agents.
 */
export function ProvidersSection({
  projectPath,
}: { projectPath?: string } = {}) {
  const remote = isRemoteCopyKey(projectPath);
  const { status } = useProjectConnection(
    remote ? (projectPath ?? null) : null,
  );
  if (remote && !projectRuntimeAvailable(status))
    return (
      <Alert>
        <AlertDescription>
          {m.runtime_error_connection_unavailable()}
        </AlertDescription>
      </Alert>
    );
  return (
    <ProvidersHost
      key={projectPath}
      projectPath={projectPath}
      remote={remote}
      machine={status?.machineName ?? undefined}
    />
  );
}

function ProvidersHost({
  projectPath,
  remote,
  machine,
}: {
  projectPath?: string;
  remote: boolean;
  machine?: string;
}) {
  const agents = useAgentSetups(remote);
  const custom = useCustomAgents();
  const integration = useMcpIntegrations(projectPath);
  const names = useAgentAdapterDictionary();
  const [manageOpen, setManageOpen] = useState(false);
  const { status, doctor } = integration;
  const label = (agent: string) => names.label(agent);
  const foundAgents =
    agents.setups?.filter(agentFound).map((setup) => setup.agent) ?? [];

  return (
    <>
      {remote && (
        <Alert>
          <AlertDescription>
            {m.settings_providers_remote_host({
              machine: machine ?? m.runtime_connection_remote_machine(),
            })}
          </AlertDescription>
        </Alert>
      )}
      {remote && (agents.loadError || integration.statusError) && (
        <Alert variant="destructive">
          <AlertDescription>
            {agents.loadError ?? integration.statusError}
          </AlertDescription>
        </Alert>
      )}
      <AgentsGroup
        agents={agents}
        custom={custom}
        integration={status}
        onRunIntegration={integration.run}
        refreshing={agents.refreshing || integration.refreshing}
        onRefresh={() => {
          void agents.refresh();
          void custom.refresh();
          void integration.loadStatus();
        }}
      />

      <SvodeIntegrationGroup
        status={status}
        doctorBridgeIncompatible={doctor?.bridgeCompatible === false}
        activity={integration.activity}
        changed={integration.changed}
        label={label}
        onManage={() => setManageOpen(true)}
        onRun={(operation) => void integration.run(operation)}
        onCopyManualConfig={() => void integration.handleCopyConfig()}
      />

      <ProvidersRuntimeGroup
        server={status?.server}
        doctor={doctor}
        doctorPending={integration.doctorPending}
        onRunDoctor={() => void integration.handleDoctor()}
      />

      {manageOpen && status ? (
        <SvodeToolsDialog
          status={status}
          foundAgents={foundAgents}
          label={label}
          run={integration.run}
          onClose={() => setManageOpen(false)}
        />
      ) : null}
    </>
  );
}
