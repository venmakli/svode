import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, mock, test } from "bun:test";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_WINDOW_CLOSE_GUARD_DOM !== "1") {
  test("native window close uses the existing content guard", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_WINDOW_CLOSE_GUARD_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 30_000);
} else {
  test("only the current guard reply can approve close; cancellation keeps the window", async () => {
    const dom = await createTestDom();
    let request: ((attempt: number) => Promise<void>) | undefined;
    let cleanup = 0;
    const results: Array<[number, boolean]> = [];
    let prepared = Promise.withResolvers<"ready" | "blocked">();
    let guards = 0;
    mock.module("@/features/artifact", () => ({
      prepareActiveContentDeactivation: () => {
        guards++;
        return prepared.promise;
      },
    }));
    mock.module("@/platform/native/window", () => ({
      registerWindowCloseGuard: async (handler: typeof request) => {
        request = handler;
        return () => {
          cleanup++;
        };
      },
      completeWindowCloseGuard: async (attempt: number, allowed: boolean) => {
        results.push([attempt, allowed]);
      },
    }));
    const { useWindowCloseGuard } = await import("./window-close-guard");
    function Window() {
      useWindowCloseGuard();
      return <div>Content</div>;
    }
    let disposed = false;
    try {
      await dom.render(<Window />);
      expect(request).toBeDefined();
      const first = request!(1);
      await request!(1); // duplicate close request cannot start another save
      expect(guards).toBe(1);
      expect(results).toEqual([]);
      prepared.resolve("blocked");
      await first;
      expect(results).toEqual([[1, false]]);
      prepared = Promise.withResolvers();
      const next = request!(2);
      prepared.resolve("ready");
      await next;
      expect(results).toEqual([
        [1, false],
        [2, true],
      ]);
      prepared = Promise.withResolvers();
      const old = request!(3);
      await dom.dispose();
      disposed = true;
      prepared.resolve("ready");
      await old;
      expect(cleanup).toBe(1);
      expect(results).toEqual([
        [1, false],
        [2, true],
      ]);
    } finally {
      if (!disposed) await dom.dispose();
    }
  });
}
