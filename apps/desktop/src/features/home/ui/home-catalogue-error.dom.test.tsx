import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, mock, test } from "bun:test";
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
  test("a denied catalogue stays actionable until the retry reply, even after RegistryChanged", async () => {
    const dom = await createTestDom();
    const { RootSpacesFollower, getSpaceSnapshot } =
      await import("@/features/space");
    const { HomeCatalogueError } = await import("./home-catalogue-error");
    const { mockNativeIpc, clearNativeMocks, emitNativeTestEvent } =
      await import("@/platform/native/testing");
    const m = await import("@/paraglide/messages.js");
    const { getLocale, setLocale } = await import("@/paraglide/runtime");
    const original = getLocale();
    const denied = {
      class: "operation",
      code: "LOCAL_HOME_CONNECTION_UNAVAILABLE",
      evidence: { failure: { class: "address_denied" } },
    };
    let restored = false;
    let retries = 0;
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    mockNativeIpc(
      (command) => {
        if (command === "retry_local_home") {
          retries++;
          if (!restored) throw denied;
          return pending;
        }
        expect(command).toBe("list_projects");
        if (!restored) throw denied;
        return [project];
      },
      { shouldMockEvents: true },
    );
    try {
      await dom.render(<HomeCatalogueError />);
      const body = dom.document.body;
      const button = () => dom.document.querySelector("button")!;
      for (const locale of ["ru", "en"] as const) {
        setLocale(locale, { reload: false });
        await act(async () => getSpaceSnapshot().loadRootSpaces());
        expect(body.textContent).toContain(m.home_project_list_unverified());
        expect(body.textContent).not.toContain(
          m.runtime_connection_reject_reason(),
        );
        await act(async () => button().click());
        expect(body.textContent).toContain(m.home_recheck_failed());
        expect(body.textContent).toContain(m.home_project_list_unverified());
      }
      await dom.render(
        <>
          <RootSpacesFollower />
          <HomeCatalogueError />
        </>,
      );
      restored = true;
      await act(async () => button().click());
      await act(async () => emitNativeTestEvent("projects:changed"));
      expect(getSpaceSnapshot().rootSpaces).toEqual([project]);
      expect(body.textContent).toContain(m.home_recheck_pending());
      await act(async () => button().click());
      expect(retries).toBe(3);
      await act(async () => finish());
      expect(body.textContent).toContain(m.home_recheck_success());
      expect(getSpaceSnapshot().rootListError).toBeNull();
    } finally {
      setLocale(original, { reload: false });
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("the returned disk needs verification, not a missing-folder warning", async () => {
    const dom = await createTestDom();
    const { getSpaceSnapshot } = await import("@/features/space");
    const { HomeCatalogueError } = await import("./home-catalogue-error");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const m = await import("@/paraglide/messages.js");
    const disk = { ...project, id: "b", name: "Disk", path: "/b" };
    const unchecked = {
      status: "broken",
      projectRestriction: "unverified",
    } as const;
    const available = {
      ...project,
      projectRestriction: "topologyLocked",
    } as const;
    let rows: SpaceInfo[] = [project, disk];
    mockNativeIpc((command) => {
      expect(command).toBe("list_projects");
      return rows;
    });
    try {
      await dom.render(<HomeCatalogueError />);
      const read = () => act(async () => getSpaceSnapshot().loadRootSpaces());
      const body = dom.document.body;
      const folder = m.home_recheck_folder({ name: disk.name });
      await read();
      expect(body.textContent).toBe("");
      rows = [
        available,
        { ...disk, status: "missing", projectRestriction: "missingFolder" },
      ];
      await read();
      expect(body.textContent).toContain(folder);
      rows = [available, { ...disk, ...unchecked }];
      await read();
      expect(body.textContent).not.toContain(folder);
      expect(body.textContent).toContain(m.home_projects_partial());
      rows = [
        { ...project, ...unchecked },
        { ...disk, ...unchecked },
      ];
      await read();
      expect(body.textContent).toContain(m.home_projects_locked());
      expect(body.textContent).toContain(m.home_projects_recheck());
      expect(body.textContent).not.toContain(folder);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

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
      expect(dom.document.body.textContent).toContain(m.home_recheck_empty());
      expect(dom.document.querySelector('[role="alert"]')).toBeNull();
      expect(getSpaceSnapshot().rootListError).toBe(null);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("one retry survives unchanged rows, reread failure and a subsequent recovery", async () => {
    const dom = await createTestDom();
    const { HomeCatalogueError, useMainCatalogueError } =
      await import("./home-catalogue-error");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const { getSpaceSnapshot } = await import("@/features/space");
    const m = await import("@/paraglide/messages.js");
    const locked: SpaceInfo = {
      ...project,
      status: "missing",
      projectRestriction: "missingFolder",
    };
    let attempts = 0;
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    mockNativeIpc(
      (_, args) => {
        const { request } = args as {
          request: { type: string; operation?: string };
        };
        if (request.type === "retry_local_home") {
          attempts++;
          return attempts === 1 ? pending : null;
        }
        expect(request.operation).toBe("list_projects");
        if (attempts === 2)
          throw {
            class: "operation",
            code: "general",
            evidence: { kind: "general", message: "Unreadable registry" },
          };
        if (attempts === 3) return [locked, { ...project, id: "control" }];
        if (attempts === 4) return [project];
        return [locked];
      },
      { rawRuntimeRequests: true },
    );
    function Home() {
      const main = useMainCatalogueError();
      return (
        <>
          <ul>
            <li>
              <HomeCatalogueError sidebar />
            </li>
          </ul>
          <main>{main && <HomeCatalogueError />}</main>
        </>
      );
    }
    try {
      await getSpaceSnapshot().loadRootSpaces();
      await dom.render(<Home />);
      const button = () => dom.document.querySelector("button")!;
      const body = dom.document.body;
      expect(dom.document.querySelectorAll("button")).toHaveLength(1);
      expect(button().closest("main")).not.toBeNull();
      expect(body.textContent).toContain(project.name);
      button().focus();
      await act(async () => {
        button().click();
        button().click();
      });
      expect(attempts).toBe(1);
      expect(body.textContent).toContain(m.home_recheck_pending());
      expect(button().getAttribute("aria-busy")).toBe("true");
      await act(async () => finish());
      expect(body.textContent).toContain(m.home_recheck_locked());
      expect(button().closest('[aria-atomic="true"]')).not.toBeNull();
      expect(dom.document.activeElement).toBe(button());
      await act(async () => button().click());
      expect(body.textContent).toContain(m.home_recheck_failed());
      expect(getSpaceSnapshot().rootSpaces).toEqual([locked]);
      await act(async () => button().click());
      expect(body.textContent).toContain(m.home_recheck_partial());
      expect(dom.document.querySelectorAll("button")).toHaveLength(1);
      expect(button().closest("main")).toBeNull();
      expect(dom.document.activeElement).toBe(button());
      await act(async () => button().click());
      expect(body.textContent).toContain(m.home_recheck_success());
      expect(dom.document.activeElement?.getAttribute("role")).toBe("status");
      expect(attempts).toBe(4);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("a newer list or window wins even after retry starts its own read", async () => {
    const dom = await createTestDom();
    const { getSpaceSnapshot, registerRootSpace } =
      await import("@/features/space");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const stale = {
      ...project,
      status: "broken",
      projectRestriction: "unverified",
    };
    const responses: unknown[] = [];
    let retries = 0;
    mockNativeIpc(
      (_, args) => {
        const { request } = args as {
          request: { type: string; operation?: string };
        };
        if (request.type === "retry_local_home") {
          retries++;
          return null;
        }
        expect(request.operation).toBe("list_projects");
        return responses.shift();
      },
      { rawRuntimeRequests: true },
    );
    try {
      function deferred() {
        let resolve!: (value: unknown) => void;
        const promise = new Promise<unknown>((done) => {
          resolve = done;
        });
        return { promise, resolve };
      }
      const first = deferred();
      responses.push(first.promise, [project]);
      const old = getSpaceSnapshot().loadRootSpaces();
      await getSpaceSnapshot().retryRootSpaces();
      expect(getSpaceSnapshot().isLoadingRoots).toBe(false);
      first.resolve([stale]);
      await old;
      expect(getSpaceSnapshot().rootSpaces).toEqual([project]);
      for (const changeWindow of [false, true]) {
        const late = deferred();
        responses.push(late.promise);
        const retry = getSpaceSnapshot().retryRootSpaces();
        await act(async () => {});
        expect(responses).toHaveLength(0);
        const next = {
          ...project,
          name: changeWindow ? "New binding" : "RegistryChanged",
        };
        if (changeWindow) registerRootSpace(next);
        else {
          responses.push([next]);
          await getSpaceSnapshot().loadRootSpaces();
        }
        late.resolve([stale]);
        await retry;
        expect(getSpaceSnapshot().rootSpaces).toEqual([next]);
        expect(getSpaceSnapshot().rootListRetry).toBe(
          changeWindow ? null : "checked",
        );
      }
      expect(retries).toBe(3);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("an active remote chat keeps local recovery in the sidebar", async () => {
    const dom = await createTestDom();
    const space = await import("@/features/space");
    const { HomeCatalogueError, useMainCatalogueError } =
      await import("./home-catalogue-error");
    const remote = { ...project, id: "svode-remote:q", path: "svode-remote:q" };
    const snapshot = {
      ...space.getSpaceSnapshot(),
      activeRootId: remote.id,
      rootSpaces: [
        remote,
        { ...project, status: "broken", projectRestriction: "unverified" },
      ],
      rootListRetry: null,
    };
    const original = space.useSpace;
    mock.module("@/features/space", () => ({
      useSpace: (selector: (state: typeof snapshot) => unknown) =>
        selector(snapshot),
    }));
    function Home() {
      const main = useMainCatalogueError();
      return (
        <>
          <aside>
            <HomeCatalogueError sidebar />
          </aside>
          <main>{main ? <HomeCatalogueError /> : "Remote chat"}</main>
        </>
      );
    }
    try {
      await dom.render(<Home />);
      expect(dom.document.querySelector("main")?.textContent).toBe(
        "Remote chat",
      );
      expect(dom.document.querySelectorAll("aside button")).toHaveLength(1);
    } finally {
      mock.module("@/features/space", () => ({ useSpace: original }));
      await dom.dispose();
    }
  });
}
