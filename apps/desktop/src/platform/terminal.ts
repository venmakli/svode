import * as m from "@/paraglide/messages.js";
import { invokeCommand as invoke } from "@/platform/native/invoke";
import { listen, type UnlistenFn } from "@/platform/native/events";
import {
  invokeRuntime,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

export interface TerminalSession {
  ptyId: string;
  cwd: string;
  shell: string;
  cols: number;
  rows: number;
}

export interface TerminalOutputEvent {
  ptyId: string;
  data: string;
  position?: number | null;
}

export interface TerminalExitEvent {
  ptyId: string;
}

export interface TerminalErrorEvent {
  ptyId: string;
  message: string;
}

export interface PanelTerminal extends TerminalSession {
  projectAddress: { machineId: string; projectId: string };
  instanceId: string;
  spaceId: string | null;
  name: string;
  createdAt: string;
  live: boolean;
}

export interface TerminalOutput {
  chunks: { position: number; data: string }[];
  gap: boolean;
  live: boolean;
  next: number;
  end: number;
}

// These addresses are issued by spawn/list and remain fixed for the PTY.
// Detached callbacks cannot accidentally send the ID to another project or
// to the managed local-only compatibility commands.
const panelProjects = new Map<string, string>();
const activePanels = new Map<string, object>();

export function attachPanelRoute(ptyId: string): void {
  activePanels.set(ptyId, {});
}

export function detachPanelRoute(ptyId: string): void {
  activePanels.delete(ptyId);
}

export interface RegisterAgentTerminalSessionInput {
  ptyId: string;
  agentSessionId: string;
  title?: string | null;
  source: string;
  sourceSessionId: string;
  shellCwd?: string | null;
  createdAt?: string | null;
}

export interface TerminalResourcePathDto {
  version: 1;
  kind: "file" | "folder" | "collection";
  projectPath: string;
  spacePath: string;
  relativePath: string;
}

export async function spawnTerminal(
  spacePath: string,
  cols: number,
  rows: number,
  projectPath: string,
): Promise<PanelTerminal> {
  const session = await invokeRuntime<PanelTerminal>("terminal_spawn", {
    spacePath,
    projectPath,
    cols,
    rows,
  });
  panelProjects.set(session.ptyId, projectPath);
  return session;
}

/** Managed Agent Sessions stay on this compatibility path until 3.9c.3. */
export function spawnManagedTerminal(
  cwd: string,
  cols: number,
  rows: number,
  mcpProjectPath?: string | null,
): Promise<TerminalSession> {
  return invoke<TerminalSession>("managed_terminal_spawn", {
    cwd,
    cols,
    rows,
    mcpProjectPath: mcpProjectPath ?? null,
  });
}

export async function listTerminals(
  projectPath: string,
): Promise<PanelTerminal[]> {
  const sessions = await invokeRuntime<PanelTerminal[]>("terminal_list", {
    projectPath,
  });
  for (const session of sessions) panelProjects.set(session.ptyId, projectPath);
  return sessions;
}

export function readTerminalOutput(
  ptyId: string,
  after: number,
): Promise<TerminalOutput> {
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath)
    return Promise.reject(new Error("Terminal has no project address"));
  return invokeRuntime("terminal_output", { projectPath, ptyId, after });
}

// Native runtime requests can be dispatched concurrently. Queue the input
// of each pane in its original call order, not the workers' scheduling order.
const pendingWrites = new Map<string, Promise<void>>();

export function writeTerminal(ptyId: string, data: string): Promise<void> {
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath) return invoke("managed_terminal_write", { ptyId, data });
  const attachment = activePanels.get(ptyId);
  const previous = pendingWrites.get(ptyId) ?? Promise.resolve();
  const current = previous
    .catch(() => {})
    .then(() => {
      if (!attachment || activePanels.get(ptyId) !== attachment) return;
      return invokeRuntime<void>("terminal_write", {
        projectPath,
        ptyId,
        data,
      });
    });
  pendingWrites.set(ptyId, current);
  void current
    .finally(() => {
      if (pendingWrites.get(ptyId) === current) pendingWrites.delete(ptyId);
    })
    .catch(() => {});
  return current;
}

export function resizeTerminal(
  ptyId: string,
  cols: number,
  rows: number,
): Promise<void> {
  const projectPath = panelProjects.get(ptyId);
  return projectPath
    ? invokeRuntime("terminal_resize", { projectPath, ptyId, cols, rows })
    : invoke("managed_terminal_resize", { ptyId, cols, rows });
}

export function killTerminal(ptyId: string): Promise<void> {
  const projectPath = panelProjects.get(ptyId);
  return projectPath
    ? invokeRuntime("terminal_kill", { projectPath, ptyId })
    : invoke("managed_terminal_kill", { ptyId });
}

export function prepareTerminalPaths(
  ptyId: string,
  paths: string[],
): Promise<string> {
  const projectPath = panelProjects.get(ptyId);
  if (isRemoteCopyKey(projectPath))
    return Promise.reject(
      new RuntimeCapabilityUnavailableError(
        m.runtime_error_remote_surface_unavailable(),
      ),
    );
  return projectPath
    ? invokeRuntime("terminal_prepare_paths", { projectPath, ptyId, paths })
    : invoke<string>("managed_terminal_prepare_paths", { ptyId, paths });
}

export async function prepareTerminalResourcePaths(
  ptyId: string,
  resources: TerminalResourcePathDto[],
): Promise<string> {
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath)
    return invoke<string>("managed_terminal_prepare_resource_paths", {
      ptyId,
      resources,
    });
  if (
    !resources.length ||
    resources.some((resource) => resource.projectPath !== projectPath)
  ) {
    throw new Error("Resource belongs to another project");
  }
  const prepared: string[] = [];
  for (const resource of resources) {
    prepared.push(
      await invokeRuntime<string>("terminal_prepare_resource_paths", {
        projectPath,
        spacePath: resource.spacePath,
        ptyId,
        version: resource.version,
        resourceKind: resource.kind,
        relativePath: resource.relativePath,
      }),
    );
  }
  return prepared.join(" ");
}

/** Managed agent binding is still local-only until 3.9c.3. */
export function supportsLocalTerminalBinding(
  projectPath: string | null,
): boolean {
  return !isRemoteCopyKey(projectPath);
}

export function registerAgentTerminalSession(
  input: RegisterAgentTerminalSessionInput,
): Promise<void> {
  return invoke("terminal_register_agent_session", { ...input });
}

export function onTerminalOutput(
  handler: (event: TerminalOutputEvent) => void,
): Promise<UnlistenFn> {
  return listen<TerminalOutputEvent>("terminal:output", (event) => {
    handler(event.payload);
  });
}

export function onTerminalExit(
  handler: (event: TerminalExitEvent) => void,
): Promise<UnlistenFn> {
  return listen<TerminalExitEvent>("terminal:exit", (event) => {
    handler(event.payload);
  });
}

export function onTerminalError(
  handler: (event: TerminalErrorEvent) => void,
): Promise<UnlistenFn> {
  return listen<TerminalErrorEvent>("terminal:error", (event) => {
    handler(event.payload);
  });
}
