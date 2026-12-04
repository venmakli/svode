import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createTestDom } from "@/shared/testing/dom";
import type { SpaceInfo } from "@/features/space";
import type {
  ProjectCopiesCatalog,
  ProjectAddress,
  CopyMutation,
} from "@/platform/project-copies/copies-api";

if (process.env.SVODE_COPIES_SETTINGS_DOM !== "1") {
  test("linked copy settings mutate only the explicit client associations", () => {
    const result = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_COPIES_SETTINGS_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (result.status !== 0) throw new Error(result.stdout + result.stderr);
    expect(result.status).toBe(0);
  }, 30_000);
} else {
  test("link, Home default and unlink use exact registered copies independent of the open window", async () => {
    const dom = await createTestDom();
    const doc = dom.document;
    const { act } = await import("react");
    const local = { machineId: "local", projectId: "same-record" };
    const remote = { machineId: "build", projectId: "same-record" };
    const remoteKey = 'svode-remote:["build","same-record"]';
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
      rootSpaces: [
        space(local.projectId, "/local/spec"),
        space(remoteKey, remoteKey, "Build"),
      ],
      activeRootId: local.projectId,
      loadRootSpaces: async () => {},
    };
    mock.module("@/features/space", () => ({
      useSpace: (select?: (value: typeof state) => unknown) =>
        select ? select(state) : state,
    }));
    mock.module("@/features/project-provisioning", () => ({
      useProjectMachines: () => [
        { machine: { id: "build", name: "Build" }, address: "example" },
      ],
    }));
    const browsed: unknown[] = [];
    mock.module("./add-machine-dialog", () => ({
      AddMachineDialog: (props: { target: unknown }) => {
        browsed.push(props.target);
        return <div data-browse />;
      },
    }));
    let catalog: ProjectCopiesCatalog = { localMachineId: "local", groups: [] };
    const mutations: { origin: ProjectAddress; mutation: CopyMutation }[] = [];
    const commands: string[] = [];
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    mockNativeIpc(
      (command, args) => {
        commands.push(command);
        if (command === "linked_project_copies") return catalog;
        if (command === "update_linked_project_copies") {
          const mutation = args as {
            origin: ProjectAddress;
            mutation: CopyMutation;
          };
          mutations.push(mutation);
          if (mutation.mutation.kind === "link") {
            catalog = {
              ...catalog,
              groups: [{ id: "group", members: [local, remote], home: local }],
            };
          } else if (mutation.mutation.kind === "setHome") {
            catalog = {
              ...catalog,
              groups: [{ ...catalog.groups[0], home: mutation.mutation.copy }],
            };
          } else {
            catalog = { ...catalog, groups: [] };
          }
          return catalog;
        }
        throw new Error("Unexpected native operation: " + command);
      },
      { shouldMockEvents: true },
    );
    const { ProjectCopiesSection } = await import("./project-copies-section");
    const m = await import("@/paraglide/messages.js");
    const tick = () => new Promise((resolve) => setTimeout(resolve, 20));
    const click = async (element: HTMLElement) => {
      await act(async () => {
        element.click();
        await tick();
      });
    };
    const button = (label: string) =>
      Array.from(doc.querySelectorAll<HTMLButtonElement>("button")).find(
        (node) => node.textContent === label,
      )!;
    const key = async (element: HTMLElement, value: string) => {
      await act(async () => {
        element.focus();
        element.dispatchEvent(
          new window.KeyboardEvent("keydown", { key: value, bubbles: true }),
        );
        await tick();
      });
    };
    const choose = async (selector: string, label: string) => {
      const select = doc.querySelector<HTMLElement>(selector)!;
      await key(select, "ArrowDown");
      const option = [
        ...doc.querySelectorAll<HTMLElement>('[role="option"]'),
      ].find((node) => node.textContent === label)!;
      expect(option).toBeDefined();
      await key(option, "Enter");
    };
    try {
      await dom.render(<ProjectCopiesSection projectPath="/local/spec" />);
      await act(tick);
      expect(doc.querySelector("#project-copy-home-default")).toBeNull();
      await click(button(m.project_copies_link()));
      await choose(
        '[aria-label="' + m.project_copies_choose_machine() + '"]',
        "Build",
      );
      await click(button("Spec"));
      expect(mutations).toEqual([
        { origin: local, mutation: { kind: "link", copy: remote } },
      ]);
      expect(doc.querySelector("#project-copy-home-default")?.textContent).toBe(
        m.settings_machines_this_computer(),
      );
      await choose("#project-copy-home-default", "Build");
      expect(mutations.at(-1)).toEqual({
        origin: local,
        mutation: { kind: "setHome", copy: remote },
      });
      expect(state.activeRootId).toBe(local.projectId);
      const unlink = [
        ...doc.querySelectorAll<HTMLButtonElement>("button"),
      ].filter((node) => node.textContent === m.project_copies_unlink());
      expect(unlink).toHaveLength(2);
      await click(unlink[1]);
      expect(mutations.at(-1)).toEqual({
        origin: local,
        mutation: { kind: "unlink", copy: remote },
      });
      expect(doc.querySelector("#project-copy-home-default")).toBeNull();
      // Inspect an additional registered copy, not a path/provision/open.
      await click(button(m.project_copies_link()));
      await choose(
        '[aria-label="' + m.project_copies_choose_machine() + '"]',
        "Build",
      );
      await click(button(m.project_copies_browse()));
      expect(browsed.at(-1)).toEqual({
        savedMachine: "build",
        linkOrigin: local,
      });
      expect(
        commands.every(
          (command) =>
            command === "linked_project_copies" ||
            command === "update_linked_project_copies",
        ),
      ).toBe(true);
      expect(state.activeRootId).toBe(local.projectId);
    } finally {
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
