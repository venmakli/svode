import { expect, test } from "bun:test";
import type {
  AgentActivityMessageDto,
  AgentSessionSnapshotDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { activitySnapshot } from "../model/testing/activity";
import {
  openAgentSessionActivity,
  type AgentActivityTransport,
} from "./activity";

const session = {
  agent: "codex",
  namespace: "native",
  sessionId: "s1",
} as const;

/** A runtime delivery driven by the test. */
function fakeTransport() {
  const deliveries: ((message: AgentActivityMessageDto) => void)[] = [];
  const unsubscribed: number[] = [];
  let failNext: unknown = null;
  const transport: AgentActivityTransport = {
    subscribe: (_, onMessage) => {
      if (failNext) {
        const error = failNext;
        failNext = null;
        return Promise.reject(error);
      }
      deliveries.push(onMessage);
      return Promise.resolve(deliveries.length);
    },
    unsubscribe: (subscription) => {
      unsubscribed.push(subscription);
      return Promise.resolve();
    },
  };
  return {
    transport,
    deliveries,
    unsubscribed,
    failNextSubscribe: (error: unknown) => {
      failNext = error;
    },
  };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

const connection = (seq: number) =>
  ({
    type: "delta",
    value: { seq, change: "connection", value: "degraded" },
  }) as const;

test("follows the snapshot and consecutive deltas", () => {
  const { transport, deliveries } = fakeTransport();
  const states: AgentSessionSnapshotDto[] = [];
  openAgentSessionActivity(
    session,
    (state) => states.push(state),
    () => {},
    transport,
  );

  deliveries[0]({ type: "snapshot", value: activitySnapshot({ seq: 2 }) });
  deliveries[0](connection(3));
  deliveries[0](connection(3));

  expect(states.map((state) => state.seq)).toEqual([2, 3]);
  expect(deliveries.length).toBe(1);
});

test("a seq gap drops the delivery and starts again from a new snapshot", async () => {
  const { transport, deliveries, unsubscribed } = fakeTransport();
  const states: AgentSessionSnapshotDto[] = [];
  openAgentSessionActivity(
    session,
    (state) => states.push(state),
    () => {},
    transport,
  );

  deliveries[0]({ type: "snapshot", value: activitySnapshot({ seq: 2 }) });
  deliveries[0](connection(5));
  await settle();

  expect(deliveries.length).toBe(2);
  expect(unsubscribed).toEqual([1]);
  deliveries[0](connection(6));
  deliveries[1]({ type: "snapshot", value: activitySnapshot({ seq: 5 }) });
  expect(states.map((state) => state.seq)).toEqual([2, 5]);
});

test("close stops the delivery and ignores late messages", async () => {
  const { transport, deliveries, unsubscribed } = fakeTransport();
  const states: AgentSessionSnapshotDto[] = [];
  const activity = openAgentSessionActivity(
    session,
    (state) => states.push(state),
    () => {},
    transport,
  );

  activity.close();
  deliveries[0]({ type: "snapshot", value: activitySnapshot() });
  await settle();

  expect(states).toEqual([]);
  expect(unsubscribed).toEqual([1]);
});

test("a refused subscription reports its error", async () => {
  const { transport, failNextSubscribe } = fakeTransport();
  const refusal = { kind: "agent_runtime", code: "session_not_found" };
  failNextSubscribe(refusal);
  const errors: unknown[] = [];
  openAgentSessionActivity(
    session,
    () => {},
    (error) => errors.push(error),
    transport,
  );
  await settle();

  expect(errors).toEqual([refusal]);
});

test("a foreign snapshot cannot replace this session and relay loss is not an agent stop", () => {
  const { transport, deliveries } = fakeTransport();
  const states: AgentSessionSnapshotDto[] = [];
  const errors: unknown[] = [];
  openAgentSessionActivity(session, (state) => states.push(state), (error) => errors.push(error), transport);
  deliveries[0]({ type: "snapshot", value: activitySnapshot({ seq: 2 }) });
  deliveries[0]({ type: "snapshot", value: activitySnapshot({
    seq: 99, session: { ...session, sessionId: "another-copy:s1" },
  }) });
  deliveries[0]({ type: "unavailable" });
  expect(states.map((state) => state.seq)).toEqual([2]);
  expect(errors).toHaveLength(1);
  deliveries[0]({ type: "snapshot", value: activitySnapshot({ seq: 9 }) });
  expect(states.map((state) => state.seq)).toEqual([2, 9]);
});

test("fork points follow item updates and disappear on gaps until a fresh snapshot", () => {
  const { transport, deliveries } = fakeTransport();
  const states: AgentSessionSnapshotDto[] = [];
  openAgentSessionActivity(session, (state) => states.push(state), () => {}, transport);
  const item = {
    id: "agent",
    turnId: "turn",
    kind: "agent_message" as const,
    media: [],
    status: null,
    hasDetail: false,
    summary: "reply",
  };
  const enabled = { ...item, forkAvailable: true };
  const available = () => {
    const message = states.at(-1)?.items[0];
    return message?.kind === "agent_message" && message.forkAvailable;
  };
  deliveries[0]({ type: "snapshot", value: activitySnapshot({ seq: 1, items: [item] }) });
  expect(available()).toBeUndefined();
  deliveries[0]({ type: "delta", value: { seq: 2, change: "item", value: enabled } });
  expect(available()).toBe(true);
  deliveries[0](connection(4));
  expect(available()).toBe(false);
  expect(states.at(-1)?.items[0].summary).toBe("reply");
  deliveries[0]({ type: "delta", value: { seq: 3, change: "item", value: enabled } });
  expect(available()).toBe(false);
  deliveries[1]({ type: "snapshot", value: activitySnapshot({ seq: 5, items: [enabled] }) });
  expect(available()).toBe(true);
  deliveries[1]({ type: "delta", value: { seq: 6, change: "item", value: item } });
  expect(available()).toBeUndefined();
  deliveries[1]({ type: "delta", value: { seq: 7, change: "item", value: enabled } });
  deliveries[1]({ type: "unavailable" });
  expect(available()).toBe(false);
});
