// Basic positional readback of a generic panel terminal. The runtime owns
// the tail and lifetime. Local live events continue to feed the active
// xterm without a new scrollback limit. The future reconnect slice replaces
// polling with its positioned stream attachment and writer admission.
import {
  readTerminalOutput,
  attachPanelRoute,
  detachPanelRoute,
  type TerminalOutputEvent,
} from "../api/terminal";
import { detachTerminalOutput, publishTerminalOutput } from "./output-bus";

interface PanelReceiver {
  position: number;
  restoring: boolean;
  pending: Map<number, string>;
  timer?: ReturnType<typeof setTimeout>;
}

const receivers = new Map<string, PanelReceiver>();
const POLL_MS = 200;

function current(id: string, receiver: PanelReceiver) {
  return receivers.get(id) === receiver;
}

function accept(
  id: string,
  receiver: PanelReceiver,
  position: number,
  data: string,
) {
  if (position <= receiver.position) return;
  receiver.pending.set(position, data);
  if (!receiver.restoring) drain(id, receiver);
}

function drain(id: string, receiver: PanelReceiver) {
  while (receiver.pending.has(receiver.position + 1)) {
    const position = receiver.position + 1;
    const data = receiver.pending.get(position)!;
    receiver.pending.delete(position);
    receiver.position = position;
    publishTerminalOutput(id, data);
  }
}

export function receivePanelOutput(event: TerminalOutputEvent) {
  const receiver = receivers.get(event.ptyId);
  if (receiver && event.position != null) {
    accept(event.ptyId, receiver, event.position, event.data);
  }
}

async function readBatch(id: string, receiver: PanelReceiver) {
  const output = await readTerminalOutput(id, receiver.position);
  if (!current(id, receiver)) return;
  // A local event might have advanced beyond the request while it ran.
  if (
    output.gap &&
    output.chunks.length &&
    output.chunks[0].position > receiver.position + 1
  ) {
    receiver.position = output.chunks[0].position - 1;
    for (const position of receiver.pending.keys()) {
      if (position <= receiver.position) receiver.pending.delete(position);
    }
  }
  for (const chunk of output.chunks) {
    if (chunk.position <= receiver.position) continue;
    receiver.pending.set(chunk.position, chunk.data);
  }
  // During hydration there is no attached xterm yet; all available history
  // is replayed by the existing xterm attachment, never as live input.
  drain(id, receiver);
  return output;
}

export function stopPanelOutput(id: string) {
  const receiver = receivers.get(id);
  if (receiver?.timer !== undefined) clearTimeout(receiver.timer);
  receivers.delete(id);
  detachPanelRoute(id);
  detachTerminalOutput(id);
}

export async function restorePanelOutput(
  id: string,
  onExit: () => void,
  onError: (error: unknown) => void,
): Promise<boolean> {
  stopPanelOutput(id);
  const receiver: PanelReceiver = {
    position: 0,
    restoring: true,
    pending: new Map(),
  };
  receivers.set(id, receiver);
  attachPanelRoute(id);
  try {
    let output = await readBatch(id, receiver);
    if (!output) return false;
    const boundary = output.end;
    while (output.next < boundary) {
      output = await readBatch(id, receiver);
      if (!output) return false;
    }
    receiver.restoring = false;
    drain(id, receiver);
    const live = output.live;
    if (!live && receiver.position >= output.end) return false;

    const poll = async () => {
      if (!current(id, receiver)) return;
      try {
        const output = await readBatch(id, receiver);
        if (!output) return;
        if (!output.live && receiver.position >= output.end) {
          onExit();
          return;
        }
        if (current(id, receiver)) {
          receiver.timer = setTimeout(() => void poll(), POLL_MS);
        }
      } catch (error) {
        if (current(id, receiver)) onError(error);
      }
    };
    receiver.timer = setTimeout(() => void poll(), POLL_MS);
    return live;
  } catch (error) {
    if (current(id, receiver)) {
      stopPanelOutput(id);
      throw error;
    }
    return false;
  }
}
