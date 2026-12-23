import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { setLocale } from "@/paraglide/runtime";

const testName =
  "the current project shows connection changes and ignores a delayed snapshot or retired copy";

if (process.env.SVODE_CONNECTION_CONTROL_TEST !== "1") {
  test(
    testName,
    () => {
      const child = spawnSync(
        process.execPath,
        ["test", fileURLToPath(import.meta.url)],
        {
          env: { ...process.env, SVODE_CONNECTION_CONTROL_TEST: "1" },
          encoding: "utf8",
        },
      );
      if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    },
    30_000,
  );
} else {
  test(testName, async () => {
    // Radix detects the DOM at module load. Other suites can import it earlier.
    const dom = await createTestDom();
    const { ProjectConnectionControl } =
      await import("./project-connection-control");
    setLocale("en", { reload: false });
    setActiveCopySession(7);
    const copy = 'svode-remote:["machine-a","project"]';
    const oldCopy = 'svode-remote:["machine-b","project"]';
    const snapshot = Promise.withResolvers<unknown>();
    let publish: ((message: unknown) => void) | undefined;
    let retried: string | undefined;
    let disconnected: string | undefined;
    let settingsMachine: string | undefined;
    const loginAttempts: Record<string, unknown>[] = [];
    const canceled: unknown[] = [];
    let sshEvent: ((message: unknown) => void) | undefined;
    mockNativeIpc(
      (command, args) => {
        if (command === "ssh_inspect_start") {
          loginAttempts.push(args as Record<string, unknown>);
          sshEvent = (
            args as {
              events: { onmessage(message: unknown): void };
            }
          ).events.onmessage;
          return null;
        }
        if (command === "ssh_inspect_cancel") {
          canceled.push(args);
          return null;
        }
        expect(command).toBe("runtime_request");
        const { request, channel } = args as {
          request: { type: string; projectPath?: string };
          channel?: { onmessage(message: unknown): void };
        };
        switch (request.type) {
          case "connect_signals":
            publish = channel?.onmessage;
            return 1;
          case "project_connection_status":
            return request.projectPath === copy
              ? snapshot.promise
              : request.projectPath === "/local/project"
                ? { phase: "connected", machineName: null }
                : null;
          case "disconnect_project_connection":
            disconnected = request.projectPath;
            return null;
          case "retry_project_connection":
            retried = request.projectPath;
            if (retried === "/local/project")
              throw {
                class: "operation",
                code: "LOCAL_HOME_CONNECTION_UNAVAILABLE",
                evidence: {
                  failure: {
                    class: "operation",
                    code: "FIRST_OPEN_INCOMPLETE",
                  },
                },
              };
            return null;
          default:
            throw new Error(`Unexpected request ${request.type}`);
        }
      },
      { rawRuntimeRequests: true },
    );

    const update = (
      projectPath: string,
      phase: string,
      copySession = 7,
      diagnostic?: string,
    ) =>
      act(async () => {
        publish?.({
          name: "runtime:connection",
          copySession,
          payload: {
            projectPath,
            status: {
              machineName: "Workstation",
              machineId: "machine-a",
              phase,
              diagnostic,
            },
          },
        });
      });
    const trigger = () =>
      dom.document.querySelector<HTMLButtonElement>(
        '[data-slot="popover-trigger"]',
      );

    try {
      await dom.render(
        <ProjectConnectionControl
          projectPath={copy}
          onOpenMachineSettings={(id) => {
            settingsMachine = id;
          }}
        />,
      );
      await update(copy, "reconnecting");
      expect(trigger()?.getAttribute("aria-label")).toBe(
        "Workstation, Reconnecting",
      );

      await act(async () =>
        snapshot.resolve({ phase: "connected", machineName: "Workstation" }),
      );
      expect(trigger()?.textContent).toContain("Reconnecting");
      await update(oldCopy, "connected");
      await update(copy, "connected", 6);
      expect(trigger()?.textContent).toContain("Reconnecting");

      await act(async () => trigger()?.click());
      const retry = Array.from(dom.document.querySelectorAll("button")).find(
        (button) => button.textContent === "Retry",
      );
      expect(retry).toBeDefined();
      await act(async () => retry?.click());
      expect(retried).toBe(copy);

      await update(copy, "restarted");
      expect(dom.document.querySelector('[role="status"]')?.textContent).toBe(
        "Workstation, Runtime restarted",
      );
      await update(copy, "updateHost");
      expect(
        dom.document.querySelector('[data-slot="popover-description"]')
          ?.textContent,
      ).toBe("Update Svode on the remote machine.");

      await update(copy, "hostUnavailable", 7, "ssh: Operation timed out");
      expect(trigger()?.textContent).toContain("Host unavailable");
      expect(
        dom.document.querySelector('[data-slot="popover-content"]')
          ?.textContent,
      ).toContain("ssh: Operation timed out");
      await update(copy, "needsLogin");
      expect(trigger()?.textContent).toContain("Login required");
      expect(loginAttempts).toHaveLength(0);
      const reconnect = () =>
        Array.from(dom.document.querySelectorAll("button")).find(
          (button) => button.textContent === "Reconnect",
        );
      await act(async () => reconnect()?.click());
      expect(loginAttempts).toHaveLength(1);
      expect(loginAttempts[0]?.savedCopy).toBe(copy);
      expect(loginAttempts[0]?.recoveryCopySession).toBe(7);
      await act(async () =>
        sshEvent?.({
          kind: "prompt",
          id: "secret",
          promptKind: "secret",
          text: "Password:",
        }),
      );
      expect(
        dom.document.querySelector<HTMLInputElement>("#ssh-response")?.type,
      ).toBe("password");
      await act(async () =>
        Array.from(dom.document.querySelectorAll("button"))
          .find((button) => button.textContent === "Cancel")
          ?.click(),
      );
      expect(canceled).toHaveLength(1);
      expect(trigger()?.textContent).toContain("Login required");

      await update(copy, "runtimeStopped");
      await act(async () => trigger()?.click());
      await act(async () => reconnect()?.click());
      expect(loginAttempts).toHaveLength(2);
      // Recovered only closes the login dialog: no open_project or navigation.
      await act(async () => sshEvent?.({ kind: "recovered" }));
      await update(copy, "connected");
      expect(trigger()?.getAttribute("aria-label")).toBe(
        "Workstation, Connected",
      );
      expect(
        dom.document.querySelector('[data-slot="dialog-content"]'),
      ).toBeNull();

      await act(async () => trigger()?.click());
      const machineSettings = [...dom.document.querySelectorAll("button")].find(
        (button) => button.textContent === "Machine settings",
      );
      expect(machineSettings).toBeDefined();
      await act(async () => machineSettings?.click());
      expect(settingsMachine).toBe("machine-a");
      await act(async () => trigger()?.click());
      await act(async () =>
        [...dom.document.querySelectorAll("button")]
          .find((button) => button.textContent === "Disconnect")
          ?.click(),
      );
      expect(disconnected).toBe(copy);
      await update(copy, "disconnected");
      expect(trigger()?.textContent).toContain("Disconnected");
      await act(async () => trigger()?.click());

      await update(copy, "machineChanged");
      expect(trigger()?.textContent).toContain("Different machine");
      await act(async () => trigger()?.click());
      expect(reconnect()).toBeUndefined();
      expect(
        dom.document.querySelector('[data-slot="popover-description"]')
          ?.textContent,
      ).toContain("bound to the original machine");

      await act(async () => setActiveCopySession(undefined));
      await dom.render(
        <ProjectConnectionControl key="local" projectPath="/local/project" />,
      );
      expect(trigger()).toBeNull(); // healthy own-machine work has no technical badge
      const localStatus = (phase: string) =>
        act(async () => {
          publish?.({
            name: "runtime:connection",
            payload: {
              projectPath: "/local/project",
              status: { phase, machineName: null },
            },
          });
        });
      await localStatus("runtimeStopped");
      expect(trigger()?.getAttribute("aria-label")).toBe(
        "This computer, Runtime stopped",
      );
      await act(async () => trigger()?.click());
      const localRetry = Array.from(
        dom.document.querySelectorAll("button"),
      ).find((button) => button.textContent === "Retry");
      expect(localRetry).toBeDefined();
      expect(reconnect()).toBeUndefined(); // no SSH login for this computer
      await act(async () => localRetry?.click());
      expect(retried).toBe("/local/project");
      expect(
        dom.document.querySelector('[role="alert"]')?.textContent,
      ).toContain("installation checked");
      await localStatus("restarted");
      expect(trigger()).toBeNull();
      await dom.render(
        <ProjectConnectionControl
          key="embedded"
          projectPath="/embedded/project"
        />,
      );
      await update(copy, "connected");
      expect(trigger()).toBeNull();
    } finally {
      snapshot.resolve(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
