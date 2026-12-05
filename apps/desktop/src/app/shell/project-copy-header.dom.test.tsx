import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createTestDom } from "@/shared/testing/dom";
import type { SpaceInfo } from "@/features/space";
import type { ProjectCopiesCatalog } from "@/platform/project-copies/copies-api";

if (process.env.SVODE_LINKED_HEADER_DOM !== "1") {
  test("header explicitly switches a guarded linked copy in the current window", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_LINKED_HEADER_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  test("header keeps blocked or disconnected source, then opens the selected exact copy", async () => {
    const dom = await createTestDom();
    const doc = dom.document;
    const { act } = await import("react");
    const { useRootProjectNavigation } = await import("@/features/home");
    const local = "same-record";
    const remote = 'svode-remote:["build","same-record"]';
    const space = (
      id: string,
      path: string,
      machineName?: string,
    ): SpaceInfo => ({
      id,
      path,
      machineName,
      name: "Spec",
      icon: "",
      description: "",
      hasSchema: false,
      hasSpaces: false,
      lastOpened: null,
      status: "ready",
      lfsState: "n/a",
    });
    const state = {
      activeRootId: local,
      activeRootPath: "/local/spec",
      rootSpaces: [space(local, "/local/spec"), space(remote, remote, "Build")],
      loadRootSpaces: async () => {},
    };
    const opened: string[] = [];
    const routes: string[] = [];
    let epoch = 0;
    let allow = false;
    mock.module("@/features/space", () => ({
      useSpace: (select: (state: unknown) => unknown) => select(state),
      getSpaceSnapshot: () => state,
      getRootOpeningEpoch: () => epoch,
      useSpaceActions: () => ({
        openRoot: async (key: string, beforeEnter?: () => Promise<boolean>) => {
          if (beforeEnter && !(await beforeEnter())) return false;
          opened.push(key);
          state.activeRootId = key;
          state.activeRootPath = key === local ? "/local/spec" : key;
          epoch++;
          return true;
        },
      }),
    }));
    mock.module("@tanstack/react-router", () => ({
      useNavigate:
        () =>
        ({ to }: { to: string }) =>
          routes.push(to),
    }));
    mock.module("./navigation-guards", () => ({
      passNavigationGuards: async () => allow,
    }));
    // The real selector remains available even without an online route.
    mock.module("@/features/runtime-connection/connection", () => ({
      useProjectConnection: () => ({ status: null }),
      projectRuntimeAvailable: () => false,
    }));
    mock.module("@/features/runtime-connection", () => ({
      ProjectConnectionControl: ({
        copySelector,
      }: {
        copySelector?: (close: () => void) => React.ReactNode;
      }) => copySelector?.(() => {}) ?? null,
    }));
    const catalog: ProjectCopiesCatalog = {
      localMachineId: "local",
      groups: [
        {
          id: "group",
          members: [
            { machineId: "local", projectId: local },
            { machineId: "build", projectId: local },
          ],
          home: { machineId: "local", projectId: local },
        },
      ],
    };
    mock.module("@/platform/project-copies/copies-api", () => ({
      readProjectCopies: async () => catalog,
      updateProjectCopies: async () => catalog,
    }));
    type DialogProps = {
      target: { savedCopy: string };
      onProjectReady: (key: string) => Promise<boolean>;
    };
    let dialog: DialogProps | undefined;
    mock.module("@/features/settings", () => ({
      AddMachineDialog: (props: DialogProps) => {
        dialog = props;
        return <div data-connection-dialog>{props.target.savedCopy}</div>;
      },
    }));
    // Narrow feature composition: use the real shared navigation hook without
    // unrelated Home sidebar/creation and settings consumer imports.
    mock.module("@/features/home", () => ({ useRootProjectNavigation }));
    const { ProjectCopyHeader } = await import("./project-copy-header");
    const m = await import("@/paraglide/messages.js");
    const tick = () => new Promise((resolve) => setTimeout(resolve, 20));
    const key = async (element: HTMLElement, value: string) => {
      await act(async () => {
        element.focus();
        element.dispatchEvent(
          new window.KeyboardEvent("keydown", { key: value, bubbles: true }),
        );
        await tick();
      });
    };
    const choose = async (name: string) => {
      const trigger = doc.querySelector<HTMLElement>(
        '[aria-label="' + m.project_copies_switch() + '"]',
      )!;
      expect(trigger).toBeDefined();
      await key(trigger, "ArrowDown");
      const option = [
        ...doc.querySelectorAll<HTMLElement>('[role="option"]'),
      ].find((node) => node.textContent === name)!;
      expect(option).toBeDefined();
      await key(option, "Enter");
    };
    try {
      await dom.render(<ProjectCopyHeader />);
      await act(tick);
      await choose("Build");
      expect(doc.querySelector("[data-connection-dialog]")).toBeNull();
      expect(opened).toEqual([]);
      allow = true;
      await choose("Build");
      expect(dialog?.target.savedCopy).toBe(remote);
      expect(state.activeRootId).toBe(local);
      await act(async () => {
        expect(await dialog!.onProjectReady(remote)).toBe(true);
      });
      expect(opened).toEqual([remote]);
      expect(routes).toEqual(["/space"]);
      expect(state.activeRootId).toBe(remote);
      await dom.render(<ProjectCopyHeader />);
      allow = false;
      await choose(m.settings_machines_this_computer());
      expect(state.activeRootId).toBe(remote);
      expect(opened).toEqual([remote]);
      allow = true;
      await choose(m.settings_machines_this_computer());
      expect(state.activeRootId).toBe(local);
      expect(opened).toEqual([remote, local]);
    } finally {
      await dom.dispose();
    }
  });
}
