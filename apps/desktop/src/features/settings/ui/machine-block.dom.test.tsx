import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_LOCAL_MACHINE_BLOCK_DOM !== "1") {
  test("prepared local Machines Connect and passive status", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_LOCAL_MACHINE_BLOCK_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 30_000);
} else {
  test("own-machine row separates explicit Connect from reading status", async () => {
    const dom = await createTestDom();
    const { MachineBlock } = await import("./machine-block");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const m = await import("@/paraglide/messages.js");
    let running = false;
    let reads = 0;
    let connects = 0;
    let deliver: ((signal: unknown) => void) | undefined;
    let hostInterest = false;
    mockNativeIpc(
      (command, args) => {
        if (command === "ssh_machine_status") {
          reads++;
          return {
            localClient: true,
            embedded: false,
            phase: running ? "connected" : "runtimeStopped",
            connected: running,
            compatibility: running ? true : null,
            lifecycle: null,
            guarantees: null,
            version: running ? "0.0.11" : null,
            cleanupPending: false,
          };
        }
        if (command === "runtime_request") {
          const { request, channel } = args as {
            request: {
              type: string;
              scope?: { kind: string };
              enabled?: boolean;
            };
            channel?: { onmessage: (signal: unknown) => void };
          };
          if (request.type === "connect_signals") {
            deliver = channel?.onmessage;
            return 1;
          }
          if (request.type === "set_signal_interest") {
            expect(request.scope?.kind).toBe("host");
            hostInterest = request.enabled === true;
            return null;
          }
          expect(request.type).toBe("retry_local_home");
          connects++;
          running = true;
          return null;
        }
        throw new Error(`Unexpected command ${command}`);
      },
      { rawRuntimeRequests: true },
    );
    const noop = () => {};
    const click = async (name: string) => {
      const button = [...dom.document.querySelectorAll("button")].find(
        (candidate) => candidate.textContent?.trim() === name,
      );
      expect(button).toBeDefined();
      await act(async () => button?.click());
    };
    try {
      await dom.render(
        <MachineBlock
          machine={null}
          catalogRevision={0}
          onConnect={noop}
          onEditAddress={noop}
          onManage={noop}
          onInspectUpdate={noop}
          onRefreshCatalog={noop}
        />,
      );
      expect(dom.document.body.textContent).toContain(
        m.runtime_connection_runtime_stopped(),
      );
      await click(m.settings_machines_check_status());
      expect(connects).toBe(0);
      expect(reads).toBe(2);
      await click(m.settings_machines_connect());
      expect(connects).toBe(1);
      expect(dom.document.body.textContent).toContain(
        m.runtime_connection_connected(),
      );
      expect(
        [...dom.document.querySelectorAll("button")].some(
          (button) =>
            button.textContent?.trim() === m.settings_machines_connect(),
        ),
      ).toBe(false);
      // An external Stop while Home is the only window invalidates the
      // catalogue relay, so the row becomes stopped without reconnecting.
      running = false;
      expect(hostInterest).toBe(true);
      await act(async () => {
        deliver?.({ name: "projects:changed", payload: null });
      });
      expect(dom.document.body.textContent).toContain(
        m.runtime_connection_runtime_stopped(),
      );
      expect(connects).toBe(1);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
  test("local Stop sends the exact displayed instance and requires explicit reconfirmation", async () => {
    const dom = await createTestDom();
    const { LocalMachineStopDialog } =
      await import("./local-machine-stop-dialog");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const m = await import("@/paraglide/messages.js");
    const status = {
      instanceId: "instance-one",
      confirmation: "instance-one/1",
      stopping: false,
      work: [],
      guarantees: {
        mode: "on_demand",
        supervisor: "detached",
        lastLogout: "unknown",
        bootStart: "not_started",
        condition: "no_user_manager",
        action: "configure_supervisor",
      },
    } as const;
    const calls: unknown[] = [];
    let refreshed = 0;
    mockNativeIpc((command, args) => {
      expect(command).toBe("local_machine_stop");
      calls.push(args);
      if (calls.length === 1)
        return {
          outcome: "needs_confirmation",
          status: { ...status, confirmation: "instance-one/2" },
        };
      throw { message: "Outcome unknown; refresh status" };
    });
    const clickStop = async () => {
      const stop = [...dom.document.querySelectorAll("button")].find(
        (button) => button.textContent?.trim() === m.settings_machines_stop(),
      );
      expect(stop).toBeDefined();
      await act(async () => stop?.click());
    };
    try {
      await dom.render(
        <LocalMachineStopDialog
          status={{ ...status, work: [] }}
          onClose={() => {}}
          onRefresh={() => {
            refreshed++;
          }}
        />,
      );
      await clickStop();
      expect(calls).toEqual([
        { instanceId: "instance-one", confirmation: "instance-one/1" },
      ]);
      expect(dom.document.body.textContent).toContain(
        m.settings_machines_inventory_changed(),
      );
      await clickStop();
      expect(calls).toEqual([
        { instanceId: "instance-one", confirmation: "instance-one/1" },
        { instanceId: "instance-one", confirmation: "instance-one/2" },
      ]);
      expect(dom.document.body.textContent).toContain(
        "Outcome unknown; refresh status",
      );
      expect(
        [...dom.document.querySelectorAll("button")].some(
          (button) => button.textContent?.trim() === m.settings_machines_stop(),
        ),
      ).toBe(false);
      expect(refreshed).toBe(2);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
