import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_SAVED_COPY_DOM !== "1") {
  test("a saved Home copy opens through the explicit connection dialog", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_SAVED_COPY_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  });
} else {
  test("a saved Home copy opens through the explicit connection dialog", async () => {
    const remote = 'svode-remote:["machine","record"]';
    const opens: string[] = [];
    const routes: string[] = [];
    const forwarded: string[] = [];
    const space = { activeRootId: null };
    const actions = {
      getWindowOpenIntent: async () => ({ kind: "home" }),
      openRoot: async (key: string) => {
        opens.push(key);
        return true;
      },
      openRootWindow: async (key: string) => {
        forwarded.push(key);
      },
    };
    mock.module("@/features/space", () => ({
      useSpace: (select: (state: typeof space) => unknown) => select(space),
      useSpaceActions: () => actions,
    }));
    const navigate = ({ to }: { to: string }) => {
      routes.push(to);
    };
    mock.module("@tanstack/react-router", () => ({
      useNavigate: () => navigate,
    }));
    const dom = await createTestDom();
    const { useRootProjectNavigation } =
      await import("./use-root-project-navigation");
    const { act, useEffect } = await import("react");
    let navigation!: ReturnType<typeof useRootProjectNavigation>;
    let allow = false;
    function Harness() {
      const current = useRootProjectNavigation({
        beforeRootOpen: async () => allow,
      });
      useEffect(() => {
        navigation = current;
      }, [current]);
      return <span>{current.remoteCopy}</span>;
    }
    try {
      await dom.render(<Harness />);
      await act(async () => {
        expect(await navigation.openProject(remote)).toBe(false);
      });
      expect(navigation.remoteCopy).toBeNull();
      allow = true;
      await act(async () => {
        expect(await navigation.openProject(remote)).toBe(true);
      });
      expect(navigation.remoteCopy).toBe(remote);
      expect(opens).toEqual([]);
      await act(async () => {
        await navigation.openPreparedRemoteCopy(remote);
      });
      expect(opens).toEqual([remote]);
      expect(routes).toEqual(["/space"]);
      expect(navigation.remoteCopy).toBeNull();
      await act(async () => {
        await navigation.openProject(remote, { otherWindow: true });
      });
      expect(forwarded).toEqual([remote]);
    } finally {
      await dom.render(null);
      await dom.dispose();
    }
  });
}
