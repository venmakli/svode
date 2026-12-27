// Window attachment state only. The runtime owns the PTY, writer and tail.
import {
  openTerminalAttachment,
  detachPanelRoute,
  takeoverTerminal,
  type TerminalAttachmentMessage,
} from "../api/terminal";
import {
  detachTerminalOutput,
  publishTerminalOutput,
  publishTerminalReplay,
} from "./output-bus";

export interface PanelConnection {
  phase:
    | "connecting"
    | "connected"
    | "reconnecting"
    | "unavailable"
    | "detached"
    | "exited";
  writable: boolean;
  owner: string | null;
  gap: boolean;
  error: string | null;
  takingOver: boolean;
}

interface PanelReceiver {
  state: PanelConnection;
  position: number | string;
  channelBacked: boolean;
  privateHost: boolean;
  onExit: () => void;
  panelOwned: boolean;
  managedViews: number;
  exitPublished: boolean;
}

const receivers = new Map<string, PanelReceiver>();
const listeners = new Map<string, Set<() => void>>();
const exits = new Set<(id: string) => void>();
export function subscribeAddressedTerminalExit(
  listener: (id: string) => void,
): () => void {
  exits.add(listener);
  return () => {
    exits.delete(listener);
  };
}
function reportExit(id: string, receiver: PanelReceiver) {
  if (!current(id, receiver) || receiver.exitPublished) return;
  receiver.exitPublished = true;
  receiver.onExit();
  exits.forEach((listener) => listener(id));
}

function current(id: string, receiver: PanelReceiver) {
  return receivers.get(id) === receiver;
}

function update(
  id: string,
  receiver: PanelReceiver,
  patch: Partial<PanelConnection>,
) {
  if (!current(id, receiver)) return;
  receiver.state = { ...receiver.state, ...patch };
  listeners.get(id)?.forEach((listener) => listener());
}

export function panelConnection(
  id: string | null,
): PanelConnection | undefined {
  return id ? receivers.get(id)?.state : undefined;
}

export function subscribePanelConnection(
  id: string | null,
  listener: () => void,
): () => void {
  if (!id) return () => {};
  const callbacks = listeners.get(id) ?? new Set();
  callbacks.add(listener);
  listeners.set(id, callbacks);
  return () => {
    callbacks.delete(listener);
    if (!callbacks.size) listeners.delete(id);
  };
}

function receive(
  id: string,
  receiver: PanelReceiver,
  message: TerminalAttachmentMessage,
) {
  if (!current(id, receiver)) return;
  if (message.kind === "snapshot") {
    // A snapshot includes only output beyond the last forwarded position.
    // Suppress ghost replies while parsing the replay, even in a live view.
    const chunks = message.value.chunks.filter(
      (chunk) => BigInt(chunk.position) > BigInt(receiver.position),
    );
    publishTerminalReplay(
      id,
      chunks.map((chunk) => chunk.data),
    );
    receiver.position = message.position;
    receiver.channelBacked = message.value.channelBacked ?? false;
    const { writer, live, gap } = message.value;
    update(id, receiver, {
      phase: live ? "connected" : "exited",
      writable: live && Boolean(writer?.grant),
      owner: writer?.name ?? null,
      gap: receiver.state.gap || gap,
      error: message.value.error ?? null,
      takingOver: false,
    });
    if (!live) reportExit(id, receiver);
    return;
  }
  if (message.kind === "delta") {
    if (BigInt(message.position) <= BigInt(receiver.position)) return;
    receiver.position = message.position;
    switch (message.value.type) {
      case "output":
        publishTerminalOutput(id, message.value.data);
        break;
      case "writer":
        // Drain previously queued read-only output before enabling input.
        if (message.value.writer?.grant) publishTerminalReplay(id, []);
        update(id, receiver, {
          writable: Boolean(message.value.writer?.grant),
          owner: message.value.writer?.name ?? null,
          takingOver: false,
        });
        break;
      case "exit":
        update(id, receiver, {
          phase: "exited",
          writable: false,
          owner: null,
          takingOver: false,
        });
        reportExit(id, receiver);
        break;
      case "error":
        update(id, receiver, { error: message.value.message });
        break;
    }
    return;
  }
  update(id, receiver, {
    phase:
      message.kind === "reconnecting"
        ? "reconnecting"
        : message.kind === "restarted"
          ? "exited"
          : "unavailable",
    writable: false,
    owner: null,
    takingOver: false,
  });
  if (message.kind === "restarted") reportExit(id, receiver);
}

function discardReceiver(id: string) {
  receivers.delete(id);
  void detachPanelRoute(id);
  detachTerminalOutput(id);
  listeners.get(id)?.forEach((listener) => listener());
}

export function stopPanelOutput(id: string) {
  const receiver = receivers.get(id);
  if (receiver) {
    receiver.panelOwned = false;
    receiver.onExit = () => {};
    if (receiver.managedViews > 0) return;
  }
  discardReceiver(id);
}

function createReceiver(
  id: string,
  panelOwned: boolean,
  onExit: () => void,
  privateHost = false,
): PanelReceiver {
  const receiver: PanelReceiver = {
    state: {
      phase: "connecting",
      writable: false,
      owner: null,
      gap: false,
      error: null,
      takingOver: false,
    },
    position: 0,
    channelBacked: false,
    privateHost,
    onExit,
    panelOwned,
    managedViews: 0,
    exitPublished: false,
  };
  receivers.set(id, receiver);
  listeners.get(id)?.forEach((listener) => listener());
  return receiver;
}

export async function restorePanelOutput(
  id: string,
  onExit: () => void,
): Promise<boolean> {
  const existing = receivers.get(id);
  if (existing?.managedViews) {
    existing.panelOwned = true;
    existing.onExit = onExit;
    if (existing.state.phase === "exited") onExit();
    return existing.state.phase !== "exited";
  }
  discardReceiver(id);
  return connectPanelOutput(id, createReceiver(id, true, onExit));
}

/** Multiple surfaces of the same PTY on one device share its position and
 * attachment; the xterm output bus still selects the last attached view. */
export function holdManagedOutput(id: string, privateHost = false): () => void {
  let receiver = receivers.get(id);
  if (!receiver) {
    receiver = createReceiver(id, false, () => {}, privateHost);
    void connectPanelOutput(id, receiver).catch(() => {});
  }
  receiver.managedViews += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    if (!receiver || !current(id, receiver)) return;
    receiver.managedViews -= 1;
    if (!receiver.panelOwned && receiver.managedViews === 0)
      discardReceiver(id);
  };
}

async function connectPanelOutput(
  id: string,
  receiver: PanelReceiver,
): Promise<boolean> {
  try {
    await openTerminalAttachment(id, receiver.position, (message) =>
      receive(id, receiver, message),
    );
    return current(id, receiver) && receiver.state.phase !== "exited";
  } catch (error) {
    if (current(id, receiver)) {
      update(id, receiver, {
        phase: "unavailable",
        writable: false,
        owner: null,
        error: error instanceof Error ? error.message : String(error),
      });
      throw error;
    }
    return false;
  }
}

/** On an explicit retry/selection, free the long-lived byte-channel streams
 * held by other panel tabs before reopening the selected one. Their PTYs and
 * renderer histories stay alive. Ordinary embedded views are not detached.
 * Private sign-in uses the separate retained host connection; its retry
 * must not disturb the ordinary project attachments. */
export async function retryPanelOutput(
  id: string,
): Promise<boolean | undefined> {
  const receiver = receivers.get(id);
  if (
    !receiver ||
    (receiver.state.phase !== "unavailable" &&
      receiver.state.phase !== "detached")
  )
    return;
  update(id, receiver, { phase: "connecting", writable: false, error: null });
  if (!receiver.privateHost)
    await Promise.all(
      [...receivers.entries()]
        .filter(
          ([other, view]) =>
            other !== id &&
            !view.privateHost &&
            view.channelBacked &&
            (view.state.phase === "connected" ||
              view.state.phase === "reconnecting"),
        )
        .map(([other, view]) => {
          update(other, view, {
            phase: "detached",
            writable: false,
            owner: null,
            takingOver: false,
          });
          return detachPanelRoute(other);
        }),
    );
  if (!current(id, receiver)) return false;
  return connectPanelOutput(id, receiver);
}

export async function takePanelControl(id: string): Promise<void> {
  const receiver = receivers.get(id);
  if (
    !receiver ||
    receiver.state.phase !== "connected" ||
    receiver.state.takingOver ||
    receiver.state.writable
  )
    return;
  update(id, receiver, { takingOver: true, error: null });
  try {
    await takeoverTerminal(id);
    // Ownership changes only when the positioned stream says it did.
  } catch (error) {
    update(id, receiver, {
      takingOver: false,
      error: error instanceof Error ? error.message : String(error),
    });
  }
}

/** The registry no longer contains this identity (closed or old runtime).
 * Preserve the current console as ended evidence, not a new shell. */
export function markPanelEnded(id: string) {
  const receiver = receivers.get(id);
  if (receiver) {
    update(id, receiver, {
      phase: "exited",
      writable: false,
      owner: null,
      takingOver: false,
    });
    reportExit(id, receiver);
  }
  void detachPanelRoute(id);
}
