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
          const { request } = args as { request: { type: string } };
          if (request.type === "connect_signals") return 1;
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
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
