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
  position: number;
  channelBacked: boolean;
  onExit: () => void;
}

const receivers = new Map<string, PanelReceiver>();
const listeners = new Map<string, Set<() => void>>();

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
  onExit: () => void,
) {
  if (!current(id, receiver)) return;
  if (message.kind === "snapshot") {
    // A snapshot includes only output beyond the last forwarded position.
    // Suppress ghost replies while parsing the replay, even in a live view.
    const chunks = message.value.chunks.filter(
      (chunk) => chunk.position > receiver.position,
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
      error: null,
      takingOver: false,
    });
    if (!live) onExit();
    return;
  }
  if (message.kind === "delta") {
    if (message.position <= receiver.position) return;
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
        onExit();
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
  if (message.kind === "restarted") onExit();
}

export function stopPanelOutput(id: string) {
  receivers.delete(id);
  void detachPanelRoute(id);
  detachTerminalOutput(id);
  listeners.get(id)?.forEach((listener) => listener());
}

export async function restorePanelOutput(
  id: string,
  onExit: () => void,
): Promise<boolean> {
  stopPanelOutput(id);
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
    onExit,
  };
  receivers.set(id, receiver);
  return connectPanelOutput(id, receiver);
}

async function connectPanelOutput(
  id: string,
  receiver: PanelReceiver,
): Promise<boolean> {
  try {
    await openTerminalAttachment(id, receiver.position, (message) =>
      receive(id, receiver, message, receiver.onExit),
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
 * renderer histories stay alive. Ordinary embedded views are not detached. */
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
  await Promise.all(
    [...receivers.entries()]
      .filter(
        ([other, view]) =>
          other !== id &&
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
  if (receiver)
    update(id, receiver, {
      phase: "exited",
      writable: false,
      owner: null,
      takingOver: false,
    });
  void detachPanelRoute(id);
}
