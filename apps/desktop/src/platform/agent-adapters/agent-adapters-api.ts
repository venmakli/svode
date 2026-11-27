import { invokeRuntime } from "@/platform/runtime/client";

export interface AgentAdapterIdentityDto {
  id: string;
  displayName: string;
}

export function listAgentAdapterIdentities(): Promise<
  AgentAdapterIdentityDto[]
> {
  return invokeRuntime<AgentAdapterIdentityDto[]>(
    "agent_adapters_list_identities",
  );
}
