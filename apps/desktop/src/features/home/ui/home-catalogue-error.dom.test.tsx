import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";
import { act } from "react";
import type { SpaceInfo } from "@/features/space";
import { createTestDom } from "@/shared/testing/dom";

const project: SpaceInfo = {
  id: "p",
  name: "Project",
  path: "/p",
  icon: "",
  description: "",
  hasSpaces: false,
  hasSchema: false,
  status: "ready",
  lastOpened: null,
  lfsState: "n/a",
};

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
  test("a stale local open refreshes Home and only explicit Retry rechecks", async () => {
    const dom = await createTestDom();
    const { HomeCatalogueError } = await import("./home-catalogue-error");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const { getSpaceSnapshot } = await import("@/features/space");
    const m = await import("@/paraglide/messages.js");
    const control = { ...project, id: "q", name: "Control", path: "/q" };
    const calls: string[] = [];
    let restricted = false;
    const provisioningRefusal = {
      kind: "general",
      message: "Protected project topology",
    };
    mockNativeIpc(
      (_, args) => {
        const { request } = args as {
          request: {
            type: string;
            operation?: string;
            params?: { id?: string };
          };
        };
        calls.push(request.operation ?? request.type);
        if (request.type === "retry_local_home") {
          restricted = false;
          return null;
        }
        if (request.operation === "open_project") {
          if (request.params?.id === control.id) return { kind: "otherWindow" };
          expect(request.params?.id).toBe(project.id);
          restricted = true;
          throw {
            class: "operation",
            code: "io",
            evidence: { kind: "io", message: "No such file or directory" },
          };
        }
        if (request.operation === "create_project") {
          restricted = true;
          throw {
            class: "operation",
            code: "general",
            evidence: provisioningRefusal,
          };
        }
        expect(request.operation).toBe("list_projects");
        return restricted
          ? [
              {
                ...project,
                status: "broken",
                projectRestriction: "unverified",
              },
              { ...control, projectRestriction: "topologyLocked" },
            ]
          : [project, control];
      },
      { rawRuntimeRequests: true },
    );
    try {
      await dom.render(<HomeCatalogueError />);
      await act(async () => getSpaceSnapshot().loadRootSpaces());
      expect(dom.document.querySelector('[role="alert"]')).toBeNull();

      await act(async () => {
        expect(await getSpaceSnapshot().openRoot(project.id)).toBe("failed");
      });
      expect(calls).toEqual(["list_projects", "open_project", "list_projects"]);
      expect(getSpaceSnapshot().rootListError).toBeNull();
      expect(getSpaceSnapshot().rootSpaces).toEqual([
        { ...project, status: "broken", projectRestriction: "unverified" },
        { ...control, projectRestriction: "topologyLocked" },
      ]);
      expect(dom.document.body.textContent).toContain(
        m.home_projects_partial(),
      );
      expect(dom.document.body.textContent).toContain(
        m.home_projects_recheck(),
      );

      await act(async () => {
        expect(await getSpaceSnapshot().openRoot(control.id)).toBe(
          "otherWindow",
        );
      });
      expect(calls.slice(3)).toEqual(["open_project"]);

      await act(async () => dom.document.querySelector("button")?.click());
      expect(calls.slice(4)).toEqual(["retry_local_home", "list_projects"]);
      expect(getSpaceSnapshot().rootSpaces).toEqual([project, control]);
      expect(dom.document.querySelector('[role="alert"]')).toBeNull();

      await act(async () => {
        await expect(
          getSpaceSnapshot().createRoot("New", "", undefined, "/new"),
        ).rejects.toEqual(provisioningRefusal);
      });
      expect(calls.slice(6)).toEqual(["create_project", "list_projects"]);
      expect(dom.document.body.textContent).toContain(
        m.home_projects_partial(),
      );
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("a pending refusal refresh cannot replace a newer explicit retry", async () => {
    const dom = await createTestDom();
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const { getSpaceSnapshot } = await import("@/features/space");
    const stale: SpaceInfo = {
      ...project,
      status: "broken",
      projectRestriction: "unverified",
    };
    let resolveRefresh!: (projects: (typeof project)[]) => void;
    const pendingRefresh = new Promise<(typeof project)[]>((resolve) => {
      resolveRefresh = resolve;
    });
    let finishRetry!: () => void;
    const pendingRetry = new Promise<void>((resolve) => {
      finishRetry = resolve;
    });
    let reads = 0;
    let retries = 0;
    mockNativeIpc(
      (_, args) => {
        const { request } = args as {
          request: { type: string; operation?: string };
        };
        if (request.type === "retry_local_home") {
          retries++;
          return pendingRetry;
        }
        if (request.operation === "open_project")
          throw { class: "operation", code: "io", evidence: { kind: "io" } };
        expect(request.operation).toBe("list_projects");
        reads++;
        if (reads === 2) return pendingRefresh;
        return reads === 3 ? [stale] : [project];
      },
      { rawRuntimeRequests: true },
    );
    try {
      await getSpaceSnapshot().loadRootSpaces();
      expect(await getSpaceSnapshot().openRoot(project.id)).toBe("failed");
      expect(reads).toBe(2);
      expect(retries).toBe(0);
      const retry = getSpaceSnapshot().retryRootSpaces();
      await getSpaceSnapshot().loadRootSpaces();
      expect(getSpaceSnapshot().isLoadingRoots).toBe(true);
      await getSpaceSnapshot().retryRootSpaces();
      expect(retries).toBe(1);
      finishRetry();
      await retry;
      expect(reads).toBe(4);
      await act(async () => resolveRefresh([stale]));
      expect(getSpaceSnapshot().rootSpaces).toEqual([project]);
      expect(getSpaceSnapshot().isLoadingRoots).toBe(false);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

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
