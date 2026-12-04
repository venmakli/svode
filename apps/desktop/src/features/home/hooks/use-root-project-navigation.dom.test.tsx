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
    const space = {
      activeRootId: null as string | null,
      loadRootSpaces: async () => {
        routes.push("refresh");
      },
    };
    let openingEpoch = 0;
    let resetCount = 0;
    let phase = "connected";
    const actions = {
      getWindowOpenIntent: async () => ({ kind: "home" }),
      openRoot: async (key: string, beforeEnter?: () => Promise<boolean>) => {
        if (beforeEnter && !(await beforeEnter())) return false;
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
      getSpaceSnapshot: () => space,
      getRootOpeningEpoch: () => openingEpoch,
    }));
    mock.module("@/features/runtime-connection/connection", () => ({
      useProjectConnection: () => ({ status: { phase } }),
      projectRuntimeAvailable: (status: { phase: string } | null) =>
        status?.phase === "connected" || status?.phase === "restarted",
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
    let associated = true;
    function Harness() {
      const current = useRootProjectNavigation({
        beforeRootOpen: async () => allow,
        validateLinkedCopy: async () => associated,
        onRootOpened: () => {
          resetCount += 1;
        },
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
      expect(routes).toEqual(["refresh", "/space"]);
      expect(resetCount).toBe(1);
      expect(navigation.remoteCopy).toBeNull();
      await act(async () => {
        await navigation.openProject(remote, { otherWindow: true });
      });
      expect(forwarded).toEqual([remote]);

      // Home retains the active project and its draft while the runtime is
      // stopped. Clicking it must offer a deliberate SSH recovery, not try
      // opening the unreachable route without an authenticated channel.
      space.activeRootId = remote;
      allow = false;
      phase = "projectUnavailable";
      await dom.render(<Harness />);
      await act(async () => {
        expect(await navigation.openProject(remote)).toBe(true);
      });
      expect(navigation.remoteCopy).toBe(remote);
      expect(opens).toEqual([remote]);
      await act(async () => {
        expect(await navigation.openPreparedRemoteCopy(remote)).toBe(true);
      });
      expect(navigation.remoteCopy).toBeNull();
      expect(opens).toEqual([remote, remote]);
      expect(resetCount).toBe(1);
      phase = "restarted";
      await dom.render(<Harness />);
      await act(async () => {
        expect(await navigation.openProject(remote)).toBe(true);
      });
      expect(navigation.remoteCopy).toBeNull();
      expect(opens).toEqual([remote, remote, remote]);
      expect(resetCount).toBe(1);

      // Settings prepares a copy without the Home selection dialog. It must
      // honor the navigation guard, then reset the old project's main surface.
      space.activeRootId = "/local-root";
      await dom.render(<Harness />);
      await act(async () => {
        expect(await navigation.openPreparedRemoteCopy(remote)).toBe(false);
      });
      expect(resetCount).toBe(1);
      expect(opens).toEqual([remote, remote, remote]);
      allow = true;
      await act(async () => {
        expect(await navigation.openPreparedRemoteCopy(remote)).toBe(true);
      });
      expect(resetCount).toBe(2);
      expect(opens).toEqual([remote, remote, remote, remote]);
      // Linked-copy choice is distinct from opening a different project.
      // The old draft is checked before connecting, and again before the
      // new copy can enter this same window (a draft can appear meanwhile).
      const oldOpens = opens.length;
      allow = false;
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(false);
      });
      expect(navigation.linkedCopy).toBeNull();
      allow = true;
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      expect(navigation.linkedCopy).toBe(remote);
      const canceled = navigation.openPreparedLinkedCopy;
      allow = false;
      await act(async () => {
        expect(await navigation.openPreparedLinkedCopy(remote)).toBe(false);
      });
      expect(opens.length).toBe(oldOpens);
      expect(space.activeRootId).toBe("/local-root");

      allow = true;
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      await act(async () => {
        expect(await canceled(remote)).toBe(false);
        expect(
          await navigation.openPreparedLinkedCopy(
            'svode-remote:["other","record"]',
          ),
        ).toBe(false);
      });
      expect(navigation.linkedCopy).toBe(remote);
      await act(async () => {
        expect(await navigation.openPreparedLinkedCopy(remote)).toBe(true);
      });
      expect(opens).toHaveLength(oldOpens + 1);
      expect(opens.at(-1)).toBe(remote);
      expect(forwarded).toEqual([remote]);
      const late = navigation.openPreparedLinkedCopy;
      await act(async () => {
        expect(await late(remote)).toBe(false);
      });

      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      associated = false;
      await act(async () => {
        expect(await navigation.openPreparedLinkedCopy(remote)).toBe(false);
      });
      expect(opens).toHaveLength(oldOpens + 1);
      associated = true;
      // Returning to the same root ID is a new opening, not the old intent.
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      const oldOpening = navigation.openPreparedLinkedCopy;
      space.activeRootId = "/other-project";
      openingEpoch++;
      space.activeRootId = "/local-root";
      openingEpoch++;
      await act(async () => {
        expect(await oldOpening(remote)).toBe(false);
      });
      expect(opens).toHaveLength(oldOpens + 1);
      // The old opening is retired even when going Home keeps the same root.
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      const beforeHome = navigation.openPreparedLinkedCopy;
      openingEpoch++;
      await act(async () => {
        expect(await beforeHome(remote)).toBe(false);
      });
      // A stale displayed selector cannot reinterpret a new active source.
      expect(
        await navigation.switchCopyInCurrentWindow(
          remote,
          "group",
          "/different-origin",
        ),
      ).toBe(false);
      // Unmounting the header retires its accepted callback too.
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            remote,
            "group",
            "/local-root",
          ),
        ).toBe(true);
      });
      const unmounted = navigation.openPreparedLinkedCopy;
      await dom.render(null);
      expect(await unmounted(remote)).toBe(false);
      await dom.render(<Harness />);
      // The active remote copy is not replaced by local until the user
      // explicitly chooses it and the old copy's guard admits the switch.
      space.activeRootId = remote;
      phase = "projectUnavailable";
      await dom.render(<Harness />);
      allow = false;
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            "/local-root",
            "group",
            remote,
          ),
        ).toBe(false);
      });
      expect(opens.at(-1)).toBe(remote);
      allow = true;
      await act(async () => {
        expect(
          await navigation.switchCopyInCurrentWindow(
            "/local-root",
            "group",
            remote,
          ),
        ).toBe(true);
      });
      expect(opens.at(-1)).toBe("/local-root");
    } finally {
      await dom.render(null);
      await dom.dispose();
    }
  });
}
