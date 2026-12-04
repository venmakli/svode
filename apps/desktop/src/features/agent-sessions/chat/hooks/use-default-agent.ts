import { useEffect, useState } from "react";
import { getActiveCopySession } from "@/platform/runtime/copy-address";
import { RuntimeCopySupersededError } from "@/platform/runtime/client";
import {useSessionExecution} from "../../hooks/session-execution-context";
import {useSessionRuntime} from "../../hooks/use-session-runtime";
import { getDefaultAgent, setDefaultAgent } from "../api/chat";
import type { DefaultAgent } from "../model/agents";
import * as m from "@/paraglide/messages.js";

export interface DefaultAgentState {
  value: DefaultAgent | null;
  loaded: boolean;
}

interface SourceState {
  listeners: Set<(value: DefaultAgent | null) => void>;
  known: DefaultAgent | null;
  revision: number;
  writes: Promise<unknown>;
}

const local: SourceState = {
  listeners: new Set(), known: null, revision: 0, writes: Promise.resolve(),
};
const remote = new Map<number|string, SourceState>();
function sourceFor(copy: number|string | undefined): SourceState {
  if (copy === undefined) return local;
  let source = remote.get(copy);
  if (!source) {
    source = { listeners: new Set(), known: null, revision: 0, writes: Promise.resolve() };
    remote.set(copy, source);
  }
  return source;
}

function publish(source: SourceState, value: DefaultAgent | null) {
  source.known = value;
  for (const listener of source.listeners) listener(value);
}

/** The default belongs to the host currently addressed, not to the window. */
export function useDefaultAgent(enabled = true): DefaultAgentState {
  const runtime = useSessionRuntime();
  const connected = enabled && runtime.connected && runtime.deviceAgentsSupported;
  const epoch = runtime.epoch;
  const lease=useSessionExecution()?.lease;
  const copy = lease?`${lease}:${runtime.sourceEpoch??""}`:getActiveCopySession();
  const source = sourceFor(copy);
  const [state, setState] = useState<{ source: SourceState; connected: boolean; epoch: number; value: DefaultAgent | null; loaded: boolean }>({
    source, connected, epoch, value: null, loaded: false,
  });
  // A different admission, connection, or epoch requires a fresh read.
  if (state.source !== source || state.connected !== connected || state.epoch !== epoch) {
    setState({ source, connected, epoch, value: null, loaded: false });
  }
  useEffect(() => {
    if (!connected) return;
    let current = true;
    const listener = (value: DefaultAgent | null) =>
      setState({ source, connected, epoch, value, loaded: true });
    source.listeners.add(listener);
    const started = source.revision;
    getDefaultAgent(lease).then(
      (value) => {
        if (!current || (lease?`${lease}:${runtime.sourceEpoch??""}`:getActiveCopySession()) !== copy) return;
        if (started !== source.revision) return listener(source.known);
        source.known = value ?? null;
        listener(source.known);
      },
      (error: unknown) => {
        if (!current || (lease?`${lease}:${runtime.sourceEpoch??""}`:getActiveCopySession()) !== copy) return;
        console.error("Failed to read the default agent:", error);
        listener(source.known);
      },
    );
    return () => {
      current = false;
      source.listeners.delete(listener);
    };
  }, [copy, connected, epoch, source,lease,runtime.sourceEpoch]);
  return connected && state.connected === connected && state.epoch === epoch && state.source === source
    ? { value: state.value, loaded: state.loaded }
    : { value: null, loaded: false };
}

export function knownDefaultAgent(): DefaultAgent | null {
  return sourceFor(getActiveCopySession()).known;
}

export function chooseDefaultAgent(next: DefaultAgent | null): Promise<void> {
  const copy = getActiveCopySession();
  const source = sourceFor(copy);
  source.revision += 1;
  publish(source, next);
  const write = source.writes.then(() => {
    if (getActiveCopySession() !== copy) {
      throw new RuntimeCopySupersededError(m.runtime_error_restarted());
    }
    return setDefaultAgent(next);
  });
  source.writes = write.catch(() => {});
  return write.catch(async (error: unknown) => {
    if (getActiveCopySession() === copy) {
      const stored = await getDefaultAgent().catch(() => source.known);
      source.revision += 1;
      publish(source, stored ?? null);
    }
    throw error;
  });
}
