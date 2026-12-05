import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_HOME_CATALOGUE_ERROR_DOM !== "1") {
  test("prepared local Home catalogue recovery", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_HOME_CATALOGUE_ERROR_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 30_000);
} else {
  test("passive reads do not start, explicit Retry restores the existing Home list", async () => {
    const dom = await createTestDom();
    const { HomeCatalogueError } = await import("./home-catalogue-error");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const m = await import("@/paraglide/messages.js");
    // The ordinary catalogue reader remains passive.
    const { getSpaceSnapshot } = await import("@/features/space");
    let running = false;
    let retries = 0;
    let reads = 0;
    mockNativeIpc(
      (command, args) => {
        expect(command).toBe("runtime_request");
        const { request } = args as {
          request: { type: string; operation?: string };
        };
        if (request.type === "retry_local_home") {
          running = true;
          retries++;
          return null;
        }
        if (request.operation === "list_projects") {
          reads++;
          if (!running)
            throw {
              class: "operation",
              code: "LOCAL_HOME_CONNECTION_UNAVAILABLE",
              evidence: {
                failure: { class: "incompatible_runtime", update_host: false },
              },
            };
          return [];
        }
        throw new Error("Unexpected request");
      },
      { rawRuntimeRequests: true },
    );
    try {
      await dom.render(<HomeCatalogueError />);
      await act(async () => getSpaceSnapshot().loadRootSpaces());
      expect(dom.document.body.textContent).toContain(
        m.runtime_connection_update_client(),
      );
      await act(async () => getSpaceSnapshot().loadRootSpaces());
      expect(retries).toBe(0);
      const button = [...dom.document.querySelectorAll("button")].find(
        (candidate) => candidate.textContent === m.changes_retry(),
      );
      expect(button).toBeDefined();
      await act(async () => button?.click());
      expect(retries).toBe(1);
      expect(reads).toBe(3);
      expect(dom.document.querySelector('[role="alert"]')).toBeNull();
      expect(getSpaceSnapshot().rootListError).toBe(null);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
