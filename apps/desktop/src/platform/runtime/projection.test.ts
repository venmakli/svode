import { expect, test } from "bun:test";
import {
  createCopyAddress,
  createRuntimeProjection,
  RuntimeCapabilityUnavailableError,
  RuntimeCopySupersededError,
  type Delivery,
  type RuntimeClient,
} from "./projection";

function recipient(session: number, watching?: Promise<void>) {
  const calls: Array<{
    request: Record<string, unknown>;
    copySession?: number;
    connectionId?: number;
    interestRevision?: number;
  }> = [];
  const released = Promise.withResolvers<void>();
  const result = Promise.withResolvers<string>();
  let publish: (message: unknown) => void = () => {
    throw new Error("No subscription");
  };
  let stream: (message: string) => void = () => {
    throw new Error("No stream");
  };
  const client: RuntimeClient = {
    async request<Result, Message>(
      request: Record<string, unknown>,
      delivery: Delivery<Message> = {},
    ) {
      const { onMessage, ...context } = delivery;
      calls.push({ request, ...context });
      if (request.type === "connect_signals" && onMessage) {
        publish = (message) => onMessage(message as Message);
        return 42 as Result;
      }
      if (request.type === "set_signal_interest") {
        if (!request.enabled) released.resolve();
        return undefined as Result;
      }
      if (request.type === "project_connection_status")
        return { phase: "connected", machineName: "owner" } as Result;
      if (request.operation === "watch_space" && watching) await watching;
      if (
        request.operation === "watch_space" ||
        request.operation === "unwatch_space"
      )
        return undefined as Result;
      if (request.operation === "read_page") return "body" as Result;
      if (
        request.operation === "navigation_read" ||
        request.operation === "open_project"
      )
        return {} as Result;
      if (request.operation === "stream" && onMessage) {
        stream = (message) => onMessage(message as Message);
        return (await result.promise) as Result;
      }
      throw { class: "capability_unavailable" };
    },
  };
  const copy = createCopyAddress((key) => key === "opaque");
  copy.setActiveCopySession(session);
  const api = createRuntimeProjection(
    client,
    {
      invoke: async <T>(command: string) => command as T,
      importVirtual: async <T>(bytes: Uint8Array) => bytes as T,
    },
    copy,
  );
  return {
    api,
    copy,
    calls,
    released,
    result,
    publish: (copySession: number) =>
      publish({ name: "projects:changed", payload: null, copySession }),
    stream: (message: string) => stream(message),
  };
}

test("a projection uses its supplied client, device and public error classes without a WebView", async () => {
  const { api, calls } = recipient(7);
  expect(await api.invokeRuntime("read_page", { path: "a.md" })).toBe("body");
  expect(calls[0]).toMatchObject({
    request: { type: "call", operation: "read_page", params: { path: "a.md" } },
    copySession: 7,
  });
  expect(await api.readProjectConnection("opaque")).toEqual({
    phase: "connected",
    machineName: "owner",
  });
  expect(calls[1]?.copySession).toBe(7);
  await expect(api.invokeRuntime("unsupported")).rejects.toBeInstanceOf(
    RuntimeCapabilityUnavailableError,
  );
  expect(await api.invokeRuntimeDeviceCommand("present", {})).toBe("present");
  expect(calls).toHaveLength(3);
});

test("identical connection and session numbers belong to independent recipients", async () => {
  const first = recipient(3);
  const other = recipient(3);
  const scope = { kind: "execution_host" } as const;
  const messages: string[] = [];
  const stop = await first.api.listenScopedSignal(scope, () =>
    messages.push("first"),
  );
  const stopOther = await other.api.listenScopedSignal(scope, () =>
    messages.push("other"),
  );
  first.publish(3);
  stop();
  await first.released.promise;
  expect(first.calls.at(-1)).toEqual({
    request: { type: "set_signal_interest", scope, enabled: false },
    connectionId: 42,
    interestRevision: 2,
    copySession: 3,
  });
  first.publish(3);
  other.publish(4);
  other.publish(3);
  expect(other.calls).toHaveLength(2);
  stopOther();
  await other.released.promise;
  other.publish(3);
  expect(messages).toEqual(["first", "other"]);
});

test("a stream and its late result cannot move to a new admission of the same copy", async () => {
  const owner = recipient(5);
  const received: string[] = [];
  const request = owner.api.openRuntimeStream<string, string>(
    "stream",
    {},
    (part) => received.push(part),
  );
  owner.stream("accepted");
  owner.copy.setActiveCopySession(6);
  owner.stream("stale");
  owner.result.resolve("late");
  await expect(request).rejects.toBeInstanceOf(RuntimeCopySupersededError);
  expect(received).toEqual(["accepted"]);
});

test("releasing one of two watch registrations never releases the remaining observer", async () => {
  const owner = recipient(3);
  const seen: string[] = [];
  const listener = () => {
    seen.push("signal");
  };
  const first = await owner.api.listenSpaceWatchSignal(listener, "opaque");
  const second = await owner.api.listenSpaceWatchSignal(listener, "opaque");
  first();
  first();
  await owner.api.spaceWatchReady("opaque");
  owner.publish(3);
  expect(seen).toEqual(["signal"]);
  expect(owner.calls.map(({ request }) => request.operation)).toEqual([
    undefined,
    "watch_space",
  ]);
  second();
  await owner.api.spaceWatchReady("opaque");
  owner.publish(3);
  expect(seen).toEqual(["signal"]);
  expect(owner.calls.at(-1)?.request.operation).toBe("unwatch_space");
});

test("only active calls capture the recipient even when arguments resemble copy keys", async () => {
  const { api, calls } = recipient(17);
  await api.invokeRuntime("navigation_read", { projectPath: "notes" });
  await api.invokeHome("open_project", { id: "opaque" });
  await api.invokeSavedNavigation("navigation_read", { projectPath: "opaque" });
  expect(calls[0]?.copySession).toBe(17);
  expect(calls[1]).not.toHaveProperty("copySession");
  expect(calls[2]).not.toHaveProperty("copySession");
  expect(calls[2]).toHaveProperty("saved", true);
});

test("a detached recipient cannot receive a pending status snapshot", async () => {
  const { api, copy } = recipient(18);
  const status = api.readProjectConnection("opaque");
  copy.setActiveCopySession(undefined);
  expect(await status).toBeNull();
});

test("watch releases reach the client while a prior confirmation is pending", async () => {
  const wait = Promise.withResolvers<void>();
  const { api, calls } = recipient(3, wait.promise);
  const started = api.updateSpaceWatch("opaque", true);
  const stopped = api.updateSpaceWatch("opaque", false);
  await stopped;
  expect(
    calls
      .slice(1)
      .map(({ request, interestRevision }) => [
        request.operation,
        interestRevision,
      ]),
  ).toEqual([
    ["watch_space", 1],
    ["unwatch_space", 2],
  ]);
  let ready = false;
  const snapshot = api.spaceWatchReady("opaque")?.then(() => {
    ready = true;
  });
  await Promise.resolve();
  expect(ready).toBe(false);
  wait.resolve();
  await Promise.all([snapshot, started]);
  expect(ready).toBe(true);
});
