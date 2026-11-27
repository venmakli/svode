import { invokeCommand, NativeChannel } from "@/platform/native/invoke";
import { invokeRuntime } from "./client";

export type FileSignalName = "file:created" | "file:changed" | "file:deleted";

export interface FileSignal {
  space?: string;
  path: string;
  kind?: "page" | "schema" | "app" | "folder" | "unknown";
  isDir?: boolean;
  parentPath?: string | null;
  affectsTree?: boolean;
  affectsMetadata?: boolean;
  writeNonce?: string;
}

export interface ContentRelocationDto {
  from: string;
  to: string;
  /** A parent Page that changed form; only its own file moved. */
  converted: boolean;
}

export type ContentRelocationSignal =
  | { space: string; phase: "started" }
  | { space: string; phase: "finished"; relocations: ContentRelocationDto[] };

type RuntimeSignal =
  | { name: FileSignalName; payload: FileSignal }
  | { name: "content:relocation"; payload: ContentRelocationSignal };

type SignalListener = (signal: RuntimeSignal) => void;

class RuntimeSignals {
  private connection: Promise<number> | undefined;
  private listeners = new Set<SignalListener>();
  private watchUpdates = new Map<string, Promise<void>>();
  private watching = new Set<string>();
  private observing = new Map<string, number>();

  private connect(): Promise<number> {
    if (this.connection) return this.connection;
    const channel = new NativeChannel<RuntimeSignal>((signal) => {
      for (const listener of this.listeners) {
        try {
          listener(signal);
        } catch (error) {
          console.error("Runtime signal handler failed:", error);
        }
      }
    });
    this.connection = invokeCommand<number>("runtime_request", {
      request: { type: "connect_signals" },
      channel,
    }).catch((error: unknown) => {
      this.connection = undefined;
      throw error;
    });
    return this.connection;
  }

  async listen(listener: SignalListener): Promise<() => void> {
    this.listeners.add(listener);
    try {
      await this.connect();
    } catch (error) {
      this.listeners.delete(listener);
      throw error;
    }
    return () => {
      this.listeners.delete(listener);
    };
  }

  watchReady(space: string): Promise<void> | undefined {
    // A watch failure already has its own error handling. The Space's
    // last-known source can still be read if watching is unavailable.
    return this.watchUpdates.get(space)?.catch(() => {});
  }

  watchSpace(space: string, watch: boolean): Promise<void> {
    const previous = this.interest(space);
    if (watch) this.watching.add(space);
    else this.watching.delete(space);
    return this.updateInterest(space, previous);
  }

  observeSpace(space: string, observe: boolean): Promise<void> {
    const previous = this.interest(space);
    const count = (this.observing.get(space) ?? 0) + (observe ? 1 : -1);
    if (count > 0) this.observing.set(space, count);
    else this.observing.delete(space);
    return this.updateInterest(space, previous);
  }

  private interest(space: string): boolean | undefined {
    if (this.watching.has(space)) return true;
    if (this.observing.has(space)) return false;
    return undefined;
  }

  private updateInterest(
    space: string,
    before: boolean | undefined,
  ): Promise<void> {
    const interest = this.interest(space);
    if (interest === before) return this.watchReady(space) ?? Promise.resolve();
    const previous = this.watchUpdates.get(space) ?? Promise.resolve();
    const update = previous
      .catch(() => {})
      .then(async () => {
        const connectionId = await this.connect();
        await invokeRuntime<void>(
          interest === undefined ? "unwatch_space" : "watch_space",
          interest === undefined ? { space } : { space, watchFiles: interest },
          connectionId,
        );
      })
      .finally(() => {
        if (this.watchUpdates.get(space) === update)
          this.watchUpdates.delete(space);
      });
    this.watchUpdates.set(space, update);
    return update;
  }
}

const clients = new WeakMap<Window, RuntimeSignals>();

function runtimeSignals(): RuntimeSignals {
  const window = globalThis.window;
  const existing = clients.get(window);
  if (existing) return existing;
  const created = new RuntimeSignals();
  clients.set(window, created);
  return created;
}

/** Join interest registered by the active Space lifecycle before a snapshot. */
export function spaceWatchReady(space: string): Promise<void> | undefined {
  return clients.get(globalThis.window)?.watchReady(space);
}

export function updateSpaceWatch(space: string, watch: boolean): Promise<void> {
  return runtimeSignals().watchSpace(space, watch);
}

export async function listenFileSignal(
  name: FileSignalName,
  handler: (payload: FileSignal) => void,
  space?: string,
): Promise<() => void> {
  const client = runtimeSignals();
  const unlisten = client.listen((signal) => {
    if (signal.name !== name) return;
    if (space && signal.payload.space && signal.payload.space !== space) return;
    handler(signal.payload);
  });
  if (space) {
    void client
      .observeSpace(space, true)
      .catch((error) =>
        console.warn("Failed to observe Space file changes:", error),
      );
  }
  const release = () => {
    if (space) {
      void client
        .observeSpace(space, false)
        .catch((error) =>
          console.warn("Failed to release Space file changes:", error),
        );
    }
  };
  try {
    const stop = await unlisten;
    return () => {
      stop();
      release();
    };
  } catch (error) {
    release();
    throw error;
  }
}

export function listenRelocationSignal(
  handler: (payload: ContentRelocationSignal) => void,
): Promise<() => void> {
  return runtimeSignals().listen((signal) => {
    if (signal.name === "content:relocation") handler(signal.payload);
  });
}
