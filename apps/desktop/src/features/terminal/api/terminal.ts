import {
  killTerminal as killTerminalCommand,
  attachPanelRoute,
  supportsLocalTerminalBinding,
  detachPanelRoute,
  listTerminals as listTerminalSessions,
  onTerminalError as listenTerminalErrors,
  onTerminalExit as listenTerminalExits,
  onTerminalOutput as listenTerminalOutput,
  prepareTerminalPaths as prepareTerminalPathInput,
  prepareTerminalResourcePaths as prepareTerminalResourcePathInput,
  registerAgentTerminalSession as registerAgentTerminalSessionCommand,
  resizeTerminal as resizeTerminalSession,
  spawnTerminal as spawnTerminalSession,
  spawnManagedTerminal as spawnManagedTerminalSession,
  readTerminalOutput as readTerminalOutputFromOwner,
  writeTerminal as writeTerminalInput,
} from "@/platform/terminal";
import type {
  RegisterAgentTerminalSessionInput,
  TerminalErrorEvent,
  TerminalExitEvent,
  TerminalOutputEvent,
  TerminalSession,
  PanelTerminal,
  TerminalOutput,
  TerminalResourcePathDto,
} from "@/platform/terminal";

export { attachPanelRoute, detachPanelRoute, supportsLocalTerminalBinding };

export type {
  TerminalErrorEvent,
  TerminalExitEvent,
  TerminalOutputEvent,
  TerminalSession,
  PanelTerminal,
  TerminalOutput,
  RegisterAgentTerminalSessionInput,
  TerminalResourcePathDto,
};

export function spawnTerminal(
  cwd: string,
  cols: number,
  rows: number,
  projectPath: string,
): Promise<TerminalSession> {
  return spawnTerminalSession(cwd, cols, rows, projectPath);
}

export function spawnManagedTerminal(
  cwd: string,
  cols: number,
  rows: number,
  mcpProjectPath?: string | null,
) {
  return spawnManagedTerminalSession(cwd, cols, rows, mcpProjectPath);
}

export function writeTerminal(ptyId: string, data: string): Promise<void> {
  return writeTerminalInput(ptyId, data);
}

export function resizeTerminal(
  ptyId: string,
  cols: number,
  rows: number,
): Promise<void> {
  return resizeTerminalSession(ptyId, cols, rows);
}

export function killTerminal(ptyId: string): Promise<void> {
  return killTerminalCommand(ptyId);
}

export function listTerminals(projectPath: string): Promise<PanelTerminal[]> {
  return listTerminalSessions(projectPath);
}

export function readTerminalOutput(
  ptyId: string,
  after: number,
): Promise<TerminalOutput> {
  return readTerminalOutputFromOwner(ptyId, after);
}

export function prepareTerminalPaths(
  ptyId: string,
  paths: string[],
): Promise<string> {
  return prepareTerminalPathInput(ptyId, paths);
}

export function prepareTerminalResourcePaths(
  ptyId: string,
  resources: TerminalResourcePathDto[],
): Promise<string> {
  return prepareTerminalResourcePathInput(ptyId, resources);
}

export function registerAgentTerminalSession(
  input: RegisterAgentTerminalSessionInput,
): Promise<void> {
  return registerAgentTerminalSessionCommand(input);
}

export function onTerminalOutput(
  handler: (event: TerminalOutputEvent) => void,
) {
  return listenTerminalOutput(handler);
}

export function onTerminalExit(handler: (event: TerminalExitEvent) => void) {
  return listenTerminalExits(handler);
}

export function onTerminalError(handler: (event: TerminalErrorEvent) => void) {
  return listenTerminalErrors(handler);
}
