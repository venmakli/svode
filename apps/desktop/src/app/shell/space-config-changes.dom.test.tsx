import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, mock, test } from "bun:test";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_CONFIG_CHANGES_DOM !== "1") {
  test("degraded Resolve uses the existing Changes window and retires its one-file lease", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CONFIG_CHANGES_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = await createTestDom();
  const calls: Array<{ command: string; args: unknown }> = [];
  let admit: ((value: string) => void) | undefined;
  const { mockNativeIpc, clearNativeMocks } =
    await import("@/platform/native/testing");
  mockNativeIpc((command, args) => {
    calls.push({ command, args });
    if (command === "begin_degraded_config_repair")
      return new Promise<string>((resolve) => {
        admit = resolve;
      });
    if (command === "end_degraded_config_repair") return null;
    throw new Error(`Unexpected command ${command}`);
  });
  mock.module("@/features/changes", () => ({
    fileChangesTarget: (input: unknown) => input,
    ChangesWindow: ({
      target,
      repairOnly,
      open,
      onOpenChange,
    }: {
      target: { spacePath: string; projectPath: string; path: string };
      repairOnly?: boolean;
      open: boolean;
      onOpenChange(open: boolean): void;
    }) =>
      open ? (
        <div data-changes data-repair={String(repairOnly)}>
          <span>
            {target.projectPath}:{target.spacePath}:{target.path}
          </span>
          <button onClick={() => onOpenChange(false)}>Close</button>
        </div>
      ) : null,
  }));
  const realSpace = await import("@/features/space");
  const { create } = await import("zustand");
  const useTestSpace = create<{
    activeRootId: string;
    activeRootPath: string;
    activeRootDegradedRoute: boolean;
  }>(() => ({
    activeRootId: "root",
    activeRootPath: "/project",
    activeRootDegradedRoute: true,
  }));
  mock.module("@/features/space", () => ({
    ...realSpace,
    useSpace: useTestSpace,
    getRootOpeningEpoch: () => 1,
  }));
  const { SpaceConfigChanges } = await import("./space-config-changes");
  const { configRepairRequest } =
    await import("@/platform/runtime/config-repair");
  const { SpaceConfigAlert } = realSpace;
  type SpaceInfo = import("@/features/space").SpaceInfo;
  const info: SpaceInfo = {
    id: "root",
    name: "Root",
    description: "",
    icon: "",
    path: "/project",
    hasSpaces: false,
    hasSchema: false,
    lastOpened: null,
    status: "ready",
    lfsState: "n/a",
    configUnreadable: { kind: "conflict" },
  };
  const before = useTestSpace.getState();
  const m = await import("@/paraglide/messages.js");
  const resolve = () =>
    [...dom.document.querySelectorAll("button")].find(
      (button) => button.textContent === m.space_config_unreadable_resolve(),
    )!;
  const changes = () => dom.document.querySelector("[data-changes]");
  test("an explicit exact degraded admission precedes Resolve; normal Changes unchanged", async () => {
    try {
      useTestSpace.setState({
        activeRootId: info.id,
        activeRootPath: info.path,
        activeRootDegradedRoute: true,
      });
      // App shell installs the resolver before an opened project's alert renders.
      await dom.render(
        <>
          <SpaceConfigChanges />
        </>,
      );
      await dom.render(
        <>
          <SpaceConfigChanges />
          <SpaceConfigAlert owner="project" space={info} />
        </>,
      );
      await act(async () => resolve().click());
      expect(changes()).toBeNull();
      expect(calls[0]).toEqual({
        command: "begin_degraded_config_repair",
        args: { projectPath: info.path, projectId: info.id },
      });
      await act(async () => admit?.("repair-token"));
      expect(changes()?.getAttribute("data-repair")).toBe("true");
      expect(changes()?.textContent).toContain(
        "/project:/project:.svode/config.json",
      );
      expect(
        configRepairRequest("git_conflict_file", {
          spacePath: info.path,
          path: ".svode/config.json",
        })?.token,
      ).toBe("repair-token");
      await act(async () =>
        (changes()?.querySelector("button") as HTMLButtonElement).click(),
      );
      expect(changes()).toBeNull();
      expect(calls.at(-1)).toEqual({
        command: "end_degraded_config_repair",
        args: { token: "repair-token" },
      });
      expect(
        configRepairRequest("git_status", { spacePath: info.path }),
      ).toBeUndefined();
      await act(async () =>
        useTestSpace.setState({ activeRootDegradedRoute: false }),
      );
      await act(async () => resolve().click());
      expect(changes()?.getAttribute("data-repair")).toBe("false");
      expect(calls).toHaveLength(2);
    } finally {
      await dom.render(null);
      useTestSpace.setState(before);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
