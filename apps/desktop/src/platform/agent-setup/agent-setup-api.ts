import { bindPrivateSignInTerminal } from "@/platform/terminal";
import type {
  AgentCheckDto,
  AgentInfoDto,
  AgentLaunchUnavailableDto,
  AgentSettingValueDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import {
  invokeLinkedSession,
  invokeRuntime,
  invokeRuntimeDeviceCommand,
} from "@/platform/runtime/client";
import { listenScopedSignal } from "@/platform/runtime/signals";
import type { TerminalSession } from "@/platform/terminal";
import * as m from "@/paraglide/messages.js";

/** Executable, CLI version and sign-in from the bounded diagnostic commands. */
export interface AgentCliDiagnosticDto {
  adapter: string;
  status: "ready" | "missing" | "unauthenticated" | "unknown";
  executablePath: string | null;
  version: string | null;
  authenticated: boolean | null;
  code: string | null;
  message: string | null;
}

export type AgentCliVersionStatusDto =
  | { state: "supported" }
  | { state: "unsupported"; minimum: string }
  | { state: "unknown" };

export type AgentAdapterInstallStateDto =
  | { state: "not_installed" }
  | { state: "installed"; version: string }
  | { state: "needs_update"; installedVersion: string };

export type AgentNodeStatusDto =
  | { state: "ready"; path: string; version: string }
  | { state: "missing" }
  | { state: "unsupported"; path: string; version: string }
  | { state: "unknown"; path: string; message: string };

export interface AgentAdapterSetupDto {
  package: string;
  pinnedVersion: string;
  install: AgentAdapterInstallStateDto;
  requiredNodeMajor: number;
  node: AgentNodeStatusDto;
}

/** What a limited agent lacks, recorded with live evidence. */
export type AgentRestrictionDto =
  | "no_terminal_continuation"
  | "no_permission_requests"
  | "turn_errors_hidden";

/** Whether Svode offers the agent for chat in this version. */
export type AgentVerdictDto =
  | { state: "supported" }
  /** The first restriction is the main one. */
  | { state: "limited"; restrictions: AgentRestrictionDto[] }
  | { state: "deferred" };

/** Setup facts of one agent; reading them starts no agent process. */
export interface AgentSetupDto {
  agent: string;
  enabled: boolean;
  verdict: AgentVerdictDto;
  /** Where the vendor explains how to install the CLI. */
  installHint: string;
  /** The agent has its own sign-in command a terminal can run. */
  canSignIn: boolean;
  cli: AgentCliDiagnosticDto;
  cliVersion: AgentCliVersionStatusDto;
  /** `null` when the agent's ACP entrypoint is its own command. */
  adapter: AgentAdapterSetupDto | null;
}

/** `kind: "agent_adapter"` errors of the install, update and enable commands. */
export type AgentAdapterErrorDto = {
  kind: "agent_adapter";
  message: string;
} & (
  | { code: "no_adapter" }
  | { code: "node_missing"; required: number }
  | { code: "node_unsupported"; version: string; required: number }
  | { code: "node_unknown"; message: string }
  | { code: "download"; package: string; message: string }
  | { code: "integrity"; package: string }
  | { code: "package"; package: string; message: string }
  | { code: "io"; message: string }
);

// Retire this read compatibility when hosts sending the old setup shape
// leave the supported client/server window.
type SetupWire = Omit<AgentSetupDto, "cliVersion"> & {
  cliVersion: AgentCliVersionStatusDto | { state: "untested" };
  cliRange?: unknown;
};

function readSetup({ cliRange: _range, cliVersion, ...setup }: SetupWire): AgentSetupDto {
  return {
    ...setup,
    cliVersion: cliVersion.state === "untested" ? { state: "supported" } : cliVersion,
  };
}

export async function listAgentSetups(): Promise<AgentSetupDto[]> {
  return (await invokeRuntime<SetupWire[]>("agent_setup_list")).map(readSetup);
}

/** Installs the adapter first when the agent needs one and has none. */
export function enableAgent(agent: string): Promise<AgentSetupDto> {
  return invokeRuntime<SetupWire>("agent_setup_enable", { agent }).then(readSetup);
}

export function disableAgent(agent: string): Promise<AgentSetupDto> {
  return invokeRuntime<SetupWire>("agent_setup_disable", { agent }).then(readSetup);
}

export function updateAgentAdapter(agent: string): Promise<AgentSetupDto> {
  return invokeRuntime<SetupWire>("agent_setup_update_adapter", { agent }).then(readSetup);
}

export function removeAgentAdapter(agent: string): Promise<AgentSetupDto> {
  return invokeRuntime<SetupWire>("agent_setup_remove_adapter", { agent }).then(readSetup);
}

/** Opens a terminal that runs the agent's own sign-in command. */
export function signInAgent(agent: string, linked?: { lease?: string; projectPath?: string; participantId?: string; instanceId?: string }): Promise<TerminalSession> {
  if (linked && (!linked.lease || !linked.projectPath || !linked.participantId || !linked.instanceId))
    return Promise.reject(new Error(m.runtime_error_connection_unavailable()));
  return invokeRuntimeDeviceCommand<TerminalSession>("agent_setup_sign_in", {
    agent,
    ...(linked ? {source:{lease:linked.lease,projectPath:linked.projectPath,participantId:linked.participantId,instanceId:linked.instanceId}} : {}),
  }).then((session) => {
    bindPrivateSignInTerminal(session.ptyId, session.hostInstanceId);
    return session;
  });
}

/** What the user enters for a custom ACP agent. */
export interface CustomAgentDefinitionDto {
  name: string;
  command: string;
  args: string[];
  /** Not meant for secrets: keys come from the login shell environment. */
  env: Record<string, string>;
}

/** Facts of a custom agent; reading them only looks its command up. */
export interface CustomAgentSetupDto extends CustomAgentDefinitionDto {
  agent: string;
  enabled: boolean;
  /** `null` when the command is not found. */
  executablePath: string | null;
  /**
   * What the agent declared in its last start with its current command,
   * arguments and variables, kept on this device; `null` while unknown.
   */
  declared: AgentInfoDto | null;
  restriction: "new_session_only" | null;
}

/** `kind: "custom_agent"` errors of the custom agent commands. */
export type CustomAgentErrorDto = {
  kind: "custom_agent";
  message: string;
} & (
  | { code: "name_missing" }
  | { code: "command_missing" }
  | { code: "invalid_variable"; name: string }
  | { code: "not_found"; agent: string }
);

export function listCustomAgents(): Promise<CustomAgentSetupDto[]> {
  return invokeRuntime<CustomAgentSetupDto[]>("agent_custom_list");
}

/**
 * `checked`: the form's passed check is of this definition, so what the
 * agent declared in it goes with the saved agent.
 */
export function addCustomAgent(
  definition: CustomAgentDefinitionDto,
  checked: boolean,
): Promise<CustomAgentSetupDto> {
  return invokeRuntime<CustomAgentSetupDto>("agent_custom_add", {
    definition,
    checked,
  });
}

/** Changes everything but the agent's id, so its sessions keep theirs. */
export function updateCustomAgent(
  agent: string,
  definition: CustomAgentDefinitionDto,
  checked: boolean,
): Promise<CustomAgentSetupDto> {
  return invokeRuntime<CustomAgentSetupDto>("agent_custom_update", {
    agent,
    definition,
    checked,
  });
}

/** Svode forgets the agent; its own sessions and configuration stay. */
export function removeCustomAgent(agent: string): Promise<void> {
  return invokeRuntime<void>("agent_custom_remove", { agent });
}

export function setCustomAgentEnabled(
  agent: string,
  enabled: boolean,
): Promise<CustomAgentSetupDto> {
  return invokeRuntime<CustomAgentSetupDto>("agent_custom_set_enabled", {
    agent,
    enabled,
  });
}

/**
 * Checks a definition before it is saved: starts the command, runs
 * `initialize` and closes it. `agent` is the custom agent being edited.
 */
export function checkCustomAgentDraft(
  agent: string | null,
  definition: CustomAgentDefinitionDto,
): Promise<AgentCheckDto> {
  return invokeRuntime<AgentCheckDto>("agent_custom_check", {
    agent,
    definition,
  });
}

/** Any window added, changed or removed a custom agent. */
export function listenCustomAgentsChanged(
  handler: () => void,
): Promise<() => void> {
  return listenScopedSignal({ kind: "execution_host" }, (signal) => {
    if (
      signal.name === "agents:custom-changed" ||
      signal.name === "runtime:refresh"
    )
      handler();
  });
}

/** A built-in agent was enabled or disabled in any window. */
export function listenAgentsEnabledChanged(
  handler: () => void,
): Promise<() => void> {
  return listenScopedSignal({ kind: "execution_host" }, (signal) => {
    if (
      signal.name === "agents:enabled-changed" ||
      signal.name === "runtime:refresh"
    )
      handler();
  });
}

/** One agent a new session offers for chat. */
export interface ChatAgentDto {
  agent: string;
  name: string;
  offer:
    | { state: "available" }
    /** The agent starts, but its own sign-in check reports no sign-in. */
    | { state: "sign_in_required" }
    | { state: "unavailable"; reason: AgentLaunchUnavailableDto };
}

/** An agent a new session does not offer, and why (DF-308). */
export interface UnofferedChatAgentDto {
  agent: string;
  reason: AgentLaunchUnavailableDto;
}

export interface ChatAgentsDto {
  /** In the order of the agent settings. */
  agents: ChatAgentDto[];
  /** The agents the chat leaves out; only the Agents collection reads them. */
  unoffered: UnofferedChatAgentDto[];
}

/** The agents a new session draft offers; starts no agent process. */
export function listChatAgents(lease?: string): Promise<ChatAgentsDto> {
  if (lease) return invokeLinkedSession<ChatAgentsDto>(lease,"agent_setup_chat_agents");
  return invokeRuntime<ChatAgentsDto>("agent_setup_chat_agents");
}

/**
 * The default agent of this device for every project (Stage 11 `03`): an
 * agent the chat offers, a custom one included, with the values of its
 * settings in the agent's terms, the mode included; a missing setting is
 * the agent's native default.
 */
export interface DefaultAgentDto {
  agent: string;
  settings: AgentSettingValueDto[];
}

/** The default agent of this device; null while none is chosen. */
export function getDefaultAgent(lease?: string): Promise<DefaultAgentDto | null> {
  if (lease) return invokeLinkedSession<DefaultAgentDto | null>(lease,"agent_default_get");
  return invokeRuntime<DefaultAgentDto | null>("agent_default_get");
}

/** Chooses the default agent of this device, or clears it with null. */
export function setDefaultAgent(
  defaultAgent: DefaultAgentDto | null, lease?: string,
): Promise<void> {
  if (lease) return invokeLinkedSession<void>(lease,"agent_default_set",{defaultAgent});
  return invokeRuntime<void>("agent_default_set", { defaultAgent });
}
