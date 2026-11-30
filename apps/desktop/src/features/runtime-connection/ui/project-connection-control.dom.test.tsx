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
    mockNativeIpc(
      (command, args) => {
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
            return request.projectPath === copy ? snapshot.promise : null;
          case "retry_project_connection":
            retried = request.projectPath;
            return null;
          default:
            throw new Error(`Unexpected request ${request.type}`);
        }
      },
      { rawRuntimeRequests: true },
    );

    const update = (projectPath: string, phase: string, copySession = 7) =>
      act(async () => {
        publish?.({
          name: "runtime:connection",
          copySession,
          payload: {
            projectPath,
            status: { machineName: "Workstation", phase },
          },
        });
      });
    const trigger = () =>
      dom.document.querySelector<HTMLButtonElement>(
        '[data-slot="popover-trigger"]',
      );

    try {
      await dom.render(<ProjectConnectionControl projectPath={copy} />);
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

      await dom.render(
        <ProjectConnectionControl projectPath="/embedded/project" />,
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
