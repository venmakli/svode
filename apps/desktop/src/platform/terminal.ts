import * as m from "@/paraglide/messages.js";
import { NativeChannel } from "@/platform/native/invoke";
import {
  invokeRuntime,
  invokeRuntimeDeviceCommand,
  invokeLinkedSession,
  openLinkedSessionStream,
  openRuntimeStream,
  RuntimeCapabilityUnavailableError,
} from "@/platform/runtime/client";
import { runtimeSignalConnection } from "@/platform/runtime/signals";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

export interface TerminalSession {
  ptyId: string;
  cwd: string;
  shell: string;
  cols: number;
  rows: number;
  /** Present only for an issued private sign-in on the local runtime. */
  hostInstanceId?: string;
}

export interface PanelTerminal extends TerminalSession {
  projectAddress: { machineId: string; projectId: string };
  instanceId: string;
  spaceId: string | null;
  name: string;
  createdAt: string;
  live: boolean;
  attemptId?: string;
  sessionBound?: boolean;
}

export interface TerminalWriter {
  name: string;
  grant: string | null;
}

// Project streams use decimal strings beyond the exact range of Number.
type TerminalPosition = number | string;

export type TerminalAttachmentMessage =
  | {
      kind: "snapshot";
      position: TerminalPosition;
      value: {
        attachmentId: string;
        writer: TerminalWriter | null;
        chunks: { position: TerminalPosition; data: string }[];
        gap: boolean;
        live: boolean;
        /** A settled private attempt's sanitized command failure. */
        error?: string;
        channelBacked?: boolean;
      };
    }
  | {
      kind: "delta";
      position: TerminalPosition;
      value:
        | { type: "output"; data: string }
        | { type: "writer"; writer: TerminalWriter | null }
        | { type: "exit" }
        | { type: "error"; message: string };
    }
  | { kind: "reconnecting" | "restarted" | "unavailable" };

// Addresses are issued by spawn/list and remain fixed for the PTY.
const panelProjects = new Map<string, string>();
const panelLeases = new Map<string, string>();
// Explicit hosted private sign-in identity.
const hostedSignIn = new Map<string, string>();
export function bindTerminalProject(
  ptyId: string,
  projectPath: string,
  lease?: string,
): void {
  panelProjects.set(ptyId, projectPath);
  if (lease) panelLeases.set(ptyId, lease);
  else panelLeases.delete(ptyId);
}
export function bindPrivateSignInTerminal(
  ptyId: string,
  hostInstanceId?: string,
): void {
  if (hostInstanceId) hostedSignIn.set(ptyId, hostInstanceId);
}
export function isHostedPrivateSignInTerminal(ptyId: string): boolean {
  return hostedSignIn.has(ptyId);
}

interface PanelRoute {
  projectPath?: string;
  hostInstanceId?: string;
  lease?: string;
  attachmentId: string | null;
  grant: string | null;
  subscription: string | null;
}
const activePanels = new Map<string, PanelRoute>();

function releasePanelSubscription(
  projectPath: string,
  subscription: string,
  lease?: string,
) {
  return (
    lease
      ? invokeLinkedSession(lease, "terminal_unsubscribe", {
          projectPath,
          subscription,
        })
      : invokeRuntime("terminal_unsubscribe", { projectPath, subscription })
  ).catch(() => {});
}

export async function openTerminalAttachment(
  ptyId: string,
  after: TerminalPosition,
  onMessage: (message: TerminalAttachmentMessage) => void,
): Promise<void> {
  const projectPath = panelProjects.get(ptyId);
  const hostInstanceId = hostedSignIn.get(ptyId);
  if (!projectPath && !hostInstanceId)
    throw new Error("Terminal has no source address");
  void detachPanelRoute(ptyId);
  const route: PanelRoute = {
    projectPath,
    hostInstanceId,
    lease: panelLeases.get(ptyId),
    attachmentId: null,
    grant: null,
    subscription: null,
  };
  activePanels.set(ptyId, route);
  const receive = (message: TerminalAttachmentMessage) => {
    if (activePanels.get(ptyId) !== route) return;
    if (message.kind === "snapshot") {
      route.attachmentId = message.value.attachmentId;
      route.grant = message.value.writer?.grant ?? null;
    } else if (message.kind === "delta") {
      if (message.value.type === "writer")
        route.grant = message.value.writer?.grant ?? null;
      if (message.value.type === "exit") route.grant = null;
    } else {
      route.attachmentId = null;
      route.grant = null;
    }
    onMessage(message);
  };
  try {
    let subscription: string;
    if (hostInstanceId) {
      subscription = await invokeRuntimeDeviceCommand<string>(
        "agent_setup_sign_in_attach",
        {
          ptyId,
          hostInstanceId,
          after,
          channel: new NativeChannel<TerminalAttachmentMessage>(receive),
        },
      );
    } else {
      const connection = route.lease
        ? undefined
        : await runtimeSignalConnection();
      if (activePanels.get(ptyId) !== route) return;
      const open = route.lease
        ? (
            operation: string,
            params: Record<string, unknown>,
            callback: (message: TerminalAttachmentMessage) => void,
          ) =>
            openLinkedSessionStream<string, TerminalAttachmentMessage>(
              route.lease!,
              operation,
              params,
              callback,
            )
        : openRuntimeStream<string, TerminalAttachmentMessage>;
      subscription = await open(
        "terminal_subscribe",
        { projectPath, ptyId, after },
        receive,
        connection,
      );
    }
    if (activePanels.get(ptyId) !== route) {
      void (hostInstanceId
        ? releaseHostedSignIn(subscription)
        : releasePanelSubscription(projectPath!, subscription, route.lease));
    } else {
      route.subscription = subscription;
    }
  } catch (error) {
    if (activePanels.get(ptyId) === route) activePanels.delete(ptyId);
    if (
      error &&
      typeof error === "object" &&
      "class" in error &&
      error.class === "transport_busy"
    ) {
      throw new Error(m.terminal_connection_busy(), { cause: error });
    }
    throw error;
  }
}

function releaseHostedSignIn(subscription: string): Promise<unknown> {
  return invokeRuntimeDeviceCommand("agent_setup_sign_in_detach", {
    subscription,
  }).catch(() => {});
}

function hostedControl<T>(
  ptyId: string,
  control: Record<string, unknown>,
): Promise<T> {
  const hostInstanceId = hostedSignIn.get(ptyId);
  if (!hostInstanceId)
    return Promise.reject(new Error(m.runtime_error_connection_unavailable()));
  return invokeRuntimeDeviceCommand<T>("agent_setup_sign_in_control", {
    ptyId,
    hostInstanceId,
    control,
  });
}

function hostedGrant(ptyId: string): string {
  const grant = activePanels.get(ptyId)?.grant;
  if (!grant) throw new Error(m.runtime_error_connection_unavailable());
  return grant;
}

export function detachPanelRoute(ptyId: string): Promise<unknown> {
  const route = activePanels.get(ptyId);
  activePanels.delete(ptyId);
  if (route?.subscription && route.hostInstanceId)
    return releaseHostedSignIn(route.subscription);
  if (route?.subscription && route.projectPath)
    return releasePanelSubscription(
      route.projectPath,
      route.subscription,
      route.lease,
    );
  return Promise.resolve();
}

function terminalCall<T>(
  ptyId: string,
  operation: string,
  params: Record<string, unknown>,
  lease: string | null | undefined = panelLeases.get(ptyId),
): Promise<T> {
  return lease
    ? invokeLinkedSession<T>(lease, operation, params)
    : invokeRuntime<T>(operation, params);
}

export async function takeoverTerminal(ptyId: string): Promise<void> {
  const route = activePanels.get(ptyId);
  const projectPath = route?.projectPath;
  const attachment = route?.attachmentId;
  if (!projectPath || !attachment || panelProjects.get(ptyId) !== projectPath)
    throw new Error(m.runtime_error_connection_unavailable());
  await terminalCall(
    ptyId,
    "terminal_takeover",
    { projectPath, ptyId, attachment },
    route?.lease ?? null,
  );
}

export interface RegisterAgentTerminalSessionInput {
  projectPath: string;
  ptyId: string;
  agentSessionId: string;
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
  bindTerminalProject(session.ptyId, projectPath);
  return session;
}

export async function spawnManagedTerminal(
  spacePath: string,
  cols: number,
  rows: number,
  projectPath: string,
  title: string,
  attemptId: string,
): Promise<PanelTerminal> {
  const session = await invokeRuntime<PanelTerminal>(
    "terminal_spawn_session",
    {
      projectPath,
      spacePath,
      cols,
      rows,
      title,
      attemptId,
    },
    { owner: "handle" },
  );
  bindTerminalProject(session.ptyId, projectPath);
  return session;
}

export async function listTerminals(
  projectPath: string,
): Promise<PanelTerminal[]> {
  const sessions = await invokeRuntime<PanelTerminal[]>("terminal_list", {
    projectPath,
  });
  for (const session of sessions)
    bindTerminalProject(session.ptyId, projectPath);
  return sessions;
}

// Native runtime requests can be dispatched concurrently. Preserve input
// order, and independently preserve resize order without blocking on a PTY
// that takes no input. Queued actions never acquire a replacement grant.
const pendingWrites = new Map<string, Promise<void>>();
const pendingResizes = new Map<string, Promise<void>>();

function queuePanelMutation(
  ptyId: string,
  pending: Map<string, Promise<void>>,
  send: (grant: string) => Promise<void>,
): Promise<void> {
  const attachment = activePanels.get(ptyId);
  const grant = attachment?.grant;
  const previous = pending.get(ptyId) ?? Promise.resolve();
  const current = previous
    .catch(() => {})
    .then(() => {
      if (
        !grant ||
        activePanels.get(ptyId) !== attachment ||
        attachment.grant !== grant ||
        attachment.projectPath !== panelProjects.get(ptyId) ||
        attachment.hostInstanceId !== hostedSignIn.get(ptyId)
      )
        return;
      return send(grant);
    });
  pending.set(ptyId, current);
  void current
    .finally(() => {
      if (pending.get(ptyId) === current) pending.delete(ptyId);
    })
    .catch(() => {});
  return current;
}

export async function writeTerminal(
  ptyId: string,
  data: string,
): Promise<void> {
  if (hostedSignIn.has(ptyId))
    return queuePanelMutation(ptyId, pendingWrites, (grant) =>
      hostedControl<void>(ptyId, { type: "write", grant, data }),
    );
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath) {
    throw new Error(m.runtime_error_connection_unavailable());
  }
  const lease = activePanels.get(ptyId)?.lease ?? null;
  return queuePanelMutation(ptyId, pendingWrites, (grant) =>
    terminalCall<void>(
      ptyId,
      "terminal_write",
      {
        projectPath,
        ptyId,
        grant,
        data,
      },
      lease,
    ),
  );
}

export async function resizeTerminal(
  ptyId: string,
  cols: number,
  rows: number,
): Promise<void> {
  if (hostedSignIn.has(ptyId))
    return queuePanelMutation(ptyId, pendingResizes, (grant) =>
      hostedControl<void>(ptyId, { type: "resize", grant, cols, rows }),
    );
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath) {
    throw new Error(m.runtime_error_connection_unavailable());
  }
  const lease = activePanels.get(ptyId)?.lease ?? null;
  return queuePanelMutation(ptyId, pendingResizes, (grant) =>
    terminalCall<void>(
      ptyId,
      "terminal_resize",
      {
        projectPath,
        ptyId,
        grant,
        cols,
        rows,
      },
      lease,
    ),
  );
}

export async function killTerminal(ptyId: string): Promise<void> {
  if (hostedSignIn.has(ptyId)) {
    await hostedControl<void>(ptyId, { type: "close" });
    await detachPanelRoute(ptyId);
    hostedSignIn.delete(ptyId);
    return;
  }
  const projectPath = panelProjects.get(ptyId);
  if (projectPath)
    return terminalCall(ptyId, "terminal_kill", { projectPath, ptyId });
  throw new Error(m.runtime_error_connection_unavailable());
}

/** A prepared drop belongs to the input grant that admitted it, not merely
 * to a still-visible PTY. Recheck immediately before the renderer pastes. */
export function captureTerminalInput(ptyId: string): () => boolean {
  const projectPath = panelProjects.get(ptyId);
  const hostInstance = hostedSignIn.get(ptyId);
  if (!projectPath && !hostInstance) {
    return () => false;
  }
  const route = activePanels.get(ptyId);
  const grant = route?.grant;
  return () =>
    Boolean(
      grant &&
      activePanels.get(ptyId) === route &&
      route?.grant === grant &&
      route.projectPath === projectPath &&
      route.hostInstanceId === hostInstance,
    ) &&
    panelProjects.get(ptyId) === projectPath &&
    hostedSignIn.get(ptyId) === hostInstance;
}

function requireCurrentInput(current: () => boolean): void {
  if (!current()) throw new Error(m.runtime_error_connection_unavailable());
}

export async function prepareTerminalPaths(
  ptyId: string,
  paths: string[],
): Promise<string> {
  if (hostedSignIn.has(ptyId))
    return hostedControl(ptyId, {
      type: "paths",
      grant: hostedGrant(ptyId),
      paths,
    });
  const projectPath = panelProjects.get(ptyId);
  if (isRemoteCopyKey(projectPath))
    return Promise.reject(
      new RuntimeCapabilityUnavailableError(
        m.runtime_error_remote_surface_unavailable(),
      ),
    );
  if (projectPath) {
    const current = captureTerminalInput(ptyId);
    requireCurrentInput(current);
    const prepared = await terminalCall<string>(
      ptyId,
      "terminal_prepare_paths",
      { projectPath, ptyId, paths },
      activePanels.get(ptyId)?.lease ?? null,
    );
    requireCurrentInput(current);
    return prepared;
  }
  throw new Error(m.runtime_error_connection_unavailable());
}

export async function prepareTerminalResourcePaths(
  ptyId: string,
  resources: TerminalResourcePathDto[],
): Promise<string> {
  if (hostedSignIn.has(ptyId)) {
    if (
      resources.some(
        (resource) =>
          isRemoteCopyKey(resource.projectPath) ||
          isRemoteCopyKey(resource.spacePath),
      )
    )
      throw new RuntimeCapabilityUnavailableError(
        m.runtime_error_remote_surface_unavailable(),
      );
    return hostedControl(ptyId, {
      type: "resources",
      grant: hostedGrant(ptyId),
      resources,
    });
  }
  const projectPath = panelProjects.get(ptyId);
  if (!projectPath) {
    throw new Error(m.runtime_error_connection_unavailable());
  }
  if (
    !resources.length ||
    resources.some((resource) => resource.projectPath !== projectPath)
  ) {
    throw new Error("Resource belongs to another project");
  }
  const current = captureTerminalInput(ptyId);
  const lease = activePanels.get(ptyId)?.lease ?? null;
  const prepared: string[] = [];
  for (const resource of resources) {
    requireCurrentInput(current);
    prepared.push(
      await terminalCall<string>(
        ptyId,
        "terminal_prepare_resource_paths",
        {
          projectPath,
          spacePath: resource.spacePath,
          ptyId,
          version: resource.version,
          resourceKind: resource.kind,
          relativePath: resource.relativePath,
        },
        lease,
      ),
    );
  }
  requireCurrentInput(current);
  return prepared.join(" ");
}

export function registerAgentTerminalSession(
  input: RegisterAgentTerminalSessionInput,
): Promise<void> {
  if (panelProjects.get(input.ptyId) !== input.projectPath)
    return Promise.reject(new Error(m.runtime_error_connection_unavailable()));
  return terminalCall(input.ptyId, "terminal_register_agent_session", {
    ...input,
  });
}
