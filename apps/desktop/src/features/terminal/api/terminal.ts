import {
  killTerminal as killTerminalCommand,
  openTerminalAttachment,
  isHostedPrivateSignInTerminal,
  takeoverTerminal,
  detachPanelRoute,
  captureTerminalInput,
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
  writeTerminal as writeTerminalInput,
} from "@/platform/terminal";
import type {
  RegisterAgentTerminalSessionInput,
  TerminalErrorEvent,
  TerminalExitEvent,
  TerminalOutputEvent,
  TerminalSession,
  PanelTerminal,
  TerminalAttachmentMessage,
  TerminalResourcePathDto,
} from "@/platform/terminal";

export {
  openTerminalAttachment,
  takeoverTerminal,
  detachPanelRoute,
  captureTerminalInput,
  isHostedPrivateSignInTerminal,
};

export type {
  TerminalErrorEvent,
  TerminalExitEvent,
  TerminalOutputEvent,
  TerminalSession,
  PanelTerminal,
  TerminalAttachmentMessage,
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
  projectPath: string,
  title: string,
  attemptId: string,
) {
  return spawnManagedTerminalSession(
    cwd,
    cols,
    rows,
    projectPath,
    title,
    attemptId,
  );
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

export {
  listenProjectConnection as onTerminalProjectConnection,
  listenRuntimeSpaceRefresh as onTerminalRuntimeRefresh,
} from "@/platform/runtime/signals";

export {
  getActiveCopySession,
  subscribeActiveCopySession,
} from "@/platform/runtime/copy-address";
