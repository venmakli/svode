import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect } from "react";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { setActiveCopySession, setActiveHostOwnedProject } from "@/platform/runtime/copy-address";
import type { ProjectConnectionStatus } from "@/platform/runtime/connection";
import { createTestDom } from "@/shared/testing/dom";

const name =
  "session runtime waits for a matching copy snapshot and ignores delayed statuses";

if (process.env.SVODE_SESSION_RUNTIME_DOM !== "1") {
  test(
    name,
    () => {
      const child = spawnSync(
        process.execPath,
        ["test", fileURLToPath(import.meta.url)],
        {
          env: { ...process.env, SVODE_SESSION_RUNTIME_DOM: "1" },
          encoding: "utf8",
        },
      );
      if (child.status !== 0) throw new Error(child.stdout + child.stderr);
      expect(child.status).toBe(0);
    },
    30_000,
  );
} else {
  test(name, async () => {
    const dom = await createTestDom();
    const projectPath = 'svode-remote:["machine-a","project"]';
    const other = 'svode-remote:["machine-b","project"]';
    const state = { activeRootPath: projectPath };
    mock.module("@/features/space", () => ({
      useSpace: (selector: (state: { activeRootPath: string }) => unknown) =>
        selector(state),
    }));
    const { useSessionRuntime } = await import("./use-session-runtime");
    let result!: ReturnType<typeof useSessionRuntime>;
    function Probe() {
      const runtime = useSessionRuntime();
      useEffect(() => {
        result = runtime;
      }, [runtime]);
      return null;
    }

    let publish: ((signal: unknown) => void) | undefined;
    const first = Promise.withResolvers<ProjectConnectionStatus | null>();
    const second = Promise.withResolvers<ProjectConnectionStatus | null>();
    const localPending = Promise.withResolvers<ProjectConnectionStatus | null>();
    const reads: Array<number | undefined> = [];
    mockNativeIpc(
      (command, args) => {
        expect(command).toBe("runtime_request");
        const { request, channel, copySession } = args as {
          request: { type: string; projectPath?: string };
          channel?: { onmessage(message: unknown): void };
          copySession?: number;
        };
        if (request.type === "connect_signals") {
          publish = channel?.onmessage;
          return 1;
        }
        expect(request.type).toBe("project_connection_status");
        expect(request.projectPath).toBe(state.activeRootPath);
        reads.push(copySession);
        return copySession === 11 ? first.promise : copySession === 12 ? second.promise : localPending.promise;
      },
      { rawRuntimeRequests: true },
    );
    const status: ProjectConnectionStatus = {
      phase: "connected",
      machineName: "Workstation",
      capabilities: ["agent_sessions", "device_agents"],
    };
    const signal = (
      copySession: number | undefined,
      path: string,
      next: ProjectConnectionStatus,
    ) =>
      act(async () =>
        publish?.({
          name: "runtime:connection",
          copySession,
          payload: { projectPath: path, status: next },
        }),
      );
    try {
      setActiveCopySession(11);
      await dom.render(<Probe />);
      expect(result).toMatchObject({
        pending: true,
        connected: false,
        available: false,
      });
      expect(reads).toEqual([11]);

      await signal(11, other, status);
      expect(result.pending).toBe(true);
      await signal(11, projectPath, status);
      expect(result).toMatchObject({
        pending: false,
        supported: true,
        deviceAgentsSupported: true,
        available: true,
      });

      // Same key after reopening is a different admission.
      await act(async () => setActiveCopySession(12));
      expect(result).toMatchObject({ pending: true, available: false });
      expect(reads).toEqual([11, 12]);
      await act(async () => first.resolve(status));
      await signal(11, projectPath, status);
      expect(result.pending).toBe(true);
      const { capabilities: _, ...withoutCapabilities } = status;
      await signal(12, projectPath, withoutCapabilities);
      expect(result).toMatchObject({
        pending: true,
        connected: false,
        available: false,
      });
      await signal(12, projectPath, {
        ...status,
        capabilities: ["agent_sessions"],
      });
      expect(result).toMatchObject({
        pending: false,
        connected: true,
        available: true,
        deviceAgentsSupported: false,
      });
      // A late initial read cannot replace a newer signal.
      await act(async () => second.resolve(status));
      expect(result.deviceAgentsSupported).toBe(false);

      await signal(12, projectPath, {
        ...status,
        capabilities: ["device_agents"],
      });
      expect(result).toMatchObject({
        pending: false,
        supported: false,
        available: false,
      });
      await signal(12, projectPath, { ...status, phase: "reconnecting" });
      expect(result).toMatchObject({
        pending: true,
        connected: false,
        available: false,
      });
      await signal(12, projectPath, { ...status, phase: "needsLogin" });
      expect(result).toMatchObject({
        pending: false,
        connected: false,
        available: false,
      });
      await signal(12, projectPath, status);
      expect(result).toMatchObject({
        pending: false,
        supported: true,
        deviceAgentsSupported: true,
        available: true,
      });
      const epoch = result.epoch;
      await act(async () => {
        const update = (next: ProjectConnectionStatus) =>
          publish?.({
            name: "runtime:connection",
            copySession: 12,
            payload: { projectPath, status: next },
          });
        update({ ...status, phase: "reconnecting" });
        update(status);
      });
      expect(result.epoch).toBe(epoch + 1);
      expect(result.available).toBe(true);

      // A prepared native path is also host-owned, even though it keeps
      // same-device attachment/sign-in presentation (remote=false).
      const local = "/prepared-copy";
      await act(async () => {
        state.activeRootPath = local;
        setActiveHostOwnedProject(local);
        setActiveCopySession(undefined);
      });
      await dom.render(<Probe />);
      expect(result).toMatchObject({ remote: false, connected: false, available: false });
      expect(reads.at(-1)).toBeUndefined();
      await signal(undefined, local, status);
      expect(result).toMatchObject({ remote: false, connected: true, available: true });
      await signal(undefined, local, {...status, phase:"disconnected"});
      expect(result).toMatchObject({ connected: false, available: false });
    } finally {
      setActiveHostOwnedProject(undefined);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
