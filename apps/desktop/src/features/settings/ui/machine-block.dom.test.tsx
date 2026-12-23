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
  for (const locale of ["en", "ru"] as const)
    test(`own-machine row separates explicit Connect from reading status in ${locale}`, async () => {
      const dom = await createTestDom();
      Object.defineProperty(navigator, "platform", {
        configurable: true,
        value: locale === "ru" ? "Win32" : "MacIntel",
      });
      const { MachineBlock } = await import("./machine-block");
      const { mockNativeIpc, clearNativeMocks } =
        await import("@/platform/native/testing");
      const m = await import("@/paraglide/messages.js");
      const { setLocale } = await import("@/paraglide/runtime");
      setLocale(locale, { reload: false });
      let running = false;
      let update: "waiting" | "rolled-back" | null = null;
      const tokens: (string | undefined)[] = [];
      let reads = 0;
      let connects = 0;
      let deliver: ((signal: unknown) => void) | undefined;
      let hostInterest = false;
      mockNativeIpc(
        (command, args) => {
          if (command === "local_machine_update") {
            const token = (args as { confirmation?: string }).confirmation;
            tokens.push(token);
            if (token === "new") {
              update = "rolled-back";
              return { outcome: "updating" };
            }
            return {
              outcome: "waiting",
              updateConfirmation: token ? "new" : "old",
              work: [
                {
                  id: 1,
                  kind: "operation",
                  operation: token ? "new-task" : "old-task",
                  address: { scope: "host" },
                },
              ],
            };
          }
          if (command === "ssh_machine_status") {
            reads++;
            return {
              localClient: true,
              installation: update && {
                state: "installed",
                active: { version: "0.0.11", kind: "desktop" },
                pending: {
                  id: "next",
                  candidate: { version: "0.0.12" },
                  error: update === "rolled-back" ? "candidate failed" : null,
                },
              },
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
        const reveal = () =>
          dom.render(
            <MachineBlock
              focused={{}}
              machine={null}
              catalogRevision={0}
              onConnect={noop}
              onEditAddress={noop}
              onManage={noop}
              onInspectUpdate={noop}
              onRefreshCatalog={noop}
            />,
          );
        await reveal();
        const trigger = dom.document.querySelector<HTMLButtonElement>(
          "section > h3 button",
        )!;
        expect(dom.document.activeElement).toBe(trigger);
        await act(async () => trigger.click());
        expect(trigger.getAttribute("aria-expanded")).toBe("false");
        await reveal();
        expect(trigger.getAttribute("aria-expanded")).toBe("true");
        expect(dom.document.activeElement).toBe(trigger);
        expect(reads).toBe(1);
        expect(dom.document.body.textContent).toContain(
          m.runtime_connection_runtime_stopped(),
        );
        const checkLocation = locale === "ru" ? "Пуск" : "Finder";
        expect(dom.document.body.textContent).not.toContain(checkLocation);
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
        expect(tokens).toEqual([]);
        update = "waiting";
        await click(m.settings_machines_check_status());
        expect(dom.document.body.textContent).toContain(checkLocation);
        await click(m.settings_machines_update_now());
        expect(dom.document.body.textContent).toContain("old-task");
        await click(m.settings_cancel());
        expect(tokens).toEqual([undefined]);
        await click(m.settings_machines_update_now());
        await click(m.settings_machines_interrupt_action());
        expect(dom.document.body.textContent).toContain(
          m.settings_machines_inventory_changed(),
        );
        expect(dom.document.body.textContent).toContain("new-task");
        expect(tokens).toEqual([undefined, "old"]);
        await click(m.settings_machines_interrupt_action());
        expect(tokens).toEqual([undefined, "old", "new"]);
        expect(dom.document.body.textContent).toContain(
          m.local_runtime_rollback({ version: "0.0.11" }),
        );
        expect(dom.document.body.textContent).toContain("candidate failed");
        expect(dom.document.body.textContent).not.toContain(
          m.settings_machines_update_now(),
        );
      } finally {
        clearNativeMocks();
        await dom.dispose();
        setLocale("en", { reload: false });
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
