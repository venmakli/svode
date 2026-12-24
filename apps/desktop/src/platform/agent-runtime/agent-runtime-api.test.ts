import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";

import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

import {
  forkAgentSession,
  subscribeAgentSession,
  unsubscribeAgentSession,
  type AgentActivityMessageDto,
  type AgentSessionKeyDto,
} from "./agent-runtime-api";

test("session activity opens and releases an ordered stream through runtime IPC", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const session: AgentSessionKeyDto = {
    agent: "codex",
    namespace: "native",
    sessionId: "existing",
  };
  const snapshot: AgentActivityMessageDto = {
    type: "snapshot",
    value: {
      seq: 8,
      session,
      connection: "ready",
      turn: {
        turnId: null,
        phase: "none",
        lastOutcome: null,
        status: {
          state: "idle",
          stopReason: null,
          source: "svode_runtime",
          confidence: "exact",
        },
      },
      items: [],
      pending: null,
      history: {
        source: "live",
        available: true,
        truncatedItems: null,
        truncatedTurns: null,
      },
      writer: "none",
      settings: [],
      commands: [],
      usage: null,
      title: null,
    },
  };
  const delta: AgentActivityMessageDto = {
    type: "delta",
    value: { seq: 9, change: "title", value: "Existing session" },
  };
  const received: AgentActivityMessageDto[] = [];
  const operations: string[] = [];

  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel } = args as {
        request: {
          type: string;
          operation: string;
          params: Record<string, unknown>;
        };
        channel?: { id: number };
      };
      expect(request.type).toBe("call");
      operations.push(request.operation);
      if (request.operation === "agent_runtime_subscribe") {
        expect(request.params).toEqual({ session });
        if (!channel) throw new Error("The runtime stream has no channel");
        const { runCallback } = (
          window as unknown as {
            __TAURI_INTERNALS__: {
              runCallback: (id: number, data: unknown) => void;
            };
          }
        ).__TAURI_INTERNALS__;
        runCallback(channel.id, { index: 1, message: delta });
        runCallback(channel.id, { index: 0, message: snapshot });
        return 7;
      }

      expect(request.operation).toBe("agent_runtime_unsubscribe");
      expect(request.params).toEqual({ subscription: 7 });
      expect(channel).toBeUndefined();
    },
    { rawRuntimeRequests: true },
  );

  try {
    const subscription = await subscribeAgentSession(session, (message) => {
      received.push(message);
    });
    expect(subscription).toBe(7);
    expect(received).toEqual([snapshot, delta]);
    await unsubscribeAgentSession(subscription);
    expect(operations).toEqual([
      "agent_runtime_subscribe",
      "agent_runtime_unsubscribe",
    ]);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});

test("a nested remote session key carries the copy lifetime and a retired stream drops late messages", async () => {
  const { setActiveCopySession } = await import("@/platform/runtime/copy-address");
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", { configurable: true, value: dom.window });
  setActiveCopySession(71);
  const session: AgentSessionKeyDto = {
    agent: "grok-build", namespace: "acp",
    sessionId: 'svode-remote:["machine","project","runtime-session:owner","same"]',
  };
  const received: AgentActivityMessageDto[] = [];
  let deliver: (message: AgentActivityMessageDto) => void = () => {};
  mockNativeIpc((command, args) => {
    expect(command).toBe("runtime_request");
    const { request, channel, copySession } = args as {
      request: { operation: string; params: Record<string, unknown> };
      channel: { id: number }; copySession: number;
    };
    expect(copySession).toBe(71);
    expect(request.params).toEqual({ session });
    const { runCallback } = (window as unknown as {
      __TAURI_INTERNALS__: { runCallback(id: number, data: unknown): void };
    }).__TAURI_INTERNALS__;
    let index = 0;
    deliver = (message) => runCallback(channel.id, { index: index++, message });
    return 1;
  }, { rawRuntimeRequests: true });
  try {
    await subscribeAgentSession(session, (message) => received.push(message));
    const delta: AgentActivityMessageDto = {
      type: "delta",
      value: {
        seq: 9,
        change: "item",
        value: {
          id: "reply",
          turnId: "turn",
          kind: "agent_message",
          status: null,
          media: [],
          hasDetail: false,
          summary: "Reply",
          messageTimestampMs: 1791434558891,
          forkAvailable: true,
        },
      },
    };
    const suggestion: AgentActivityMessageDto = {
      type: "delta",
      value: { seq: 10, change: "prompt_suggestion", value: "continue" },
    };
    deliver(delta);
    deliver(suggestion);
    expect(received).toEqual([delta, suggestion]);
    setActiveCopySession(72);
    deliver(suggestion);
    deliver({ type: "unavailable" });
    expect(received).toEqual([delta, suggestion]);
  } finally {
    setActiveCopySession(undefined);
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", { configurable: true, value: previousWindow });
    dom.window.close();
  }
});

test("fork keeps linked ownership, submits a version instead of a cursor and never retries a lost reply", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", { configurable: true, value: dom.window });
  const source: AgentSessionKeyDto = { agent: "fixture", namespace: "acp", sessionId: "source" };
  const branch = { ...source, sessionId: "new" };
  const session = { ...source, projectPath: "/project", lease: "copy" };
  let calls = 0;
  mockNativeIpc((command, args) => {
    expect(command).toBe("runtime_request");
    expect((args as { request: unknown }).request).toEqual({
      type: "linked_session_call",
      operation: "agent_runtime_fork_session",
      lease: "copy",
      params: { projectPath: "/project", session: source, itemId: "item", seq: 4, forkEpoch: "generation" },
    });
    if (++calls === 2) throw { class: "operation_outcome_unknown" };
    return { outcome: "opened", sessionId: "catalog:new", session: branch };
  }, { rawRuntimeRequests: true });
  try {
    const fork = () => forkAgentSession("/project", session, "item", 4, "generation");
    expect(await fork()).toEqual({
      outcome: "opened",
      sessionId: "catalog:new",
      session: { ...branch, projectPath: "/project", lease: "copy" },
    });
    expect(await fork()).toEqual({ outcome: "unknown" });
    expect(calls).toBe(2);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", { configurable: true, value: previousWindow });
    dom.window.close();
  }
});
