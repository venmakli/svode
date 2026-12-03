import { expect, test, mock } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

if (process.env.SVODE_TERMINAL_PROJECT_TEST !== "1") {
  test("panel terminals detach and restore through the runtime registry", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_TERMINAL_PROJECT_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 20_000);
} else {
  type Session = {
    ptyId: string;
    cwd: string;
    shell: string;
    cols: number;
    rows: number;
    projectAddress: { machineId: string; projectId: string };
    instanceId: string;
    spaceId: string | null;
    name: string;
    createdAt: string;
    live: boolean;
  };
  const hosts = new Map<string, Session[]>();
  const chunks = new Map<string, string[]>();
  const operations: { name: string; params: Record<string, unknown> }[] = [];
  let counter = 0;
  mock.module("@/platform/runtime/client", () => ({
    RuntimeCapabilityUnavailableError: Error,
    invokeRuntime: async (name: string, params: Record<string, unknown>) => {
      operations.push({ name, params });
      const project = params.projectPath as string;
      const list = hosts.get(project) ?? [];
      if (name === "terminal_list") return list;
      if (name === "terminal_spawn") {
        const ptyId = "pty-" + ++counter;
        const session: Session = {
          ptyId,
          cwd: "/execution-machine/" + ptyId,
          shell: "sh",
          cols: 80,
          rows: 24,
          spaceId: null,
          name: project,
          projectAddress: { machineId: "fixture", projectId: project },
          instanceId: "instance",
          live: true,
          createdAt: "2026-12-03T10:00:00Z",
        };
        hosts.set(project, [...list, session]);
        chunks.set(ptyId, [project + " output"]);
        return session;
      }
      const id = params.ptyId as string;
      const session = list.find((item) => item.ptyId === id);
      if (!session) throw new Error("wrong project");
      if (name === "terminal_output") {
        const all = chunks.get(id)!;
        const after = params.after as number;
        return {
          chunks: all
            .slice(after)
            .map((data, i) => ({ position: after + i + 1, data })),
          next: all.length,
          end: all.length,
          gap: false,
          live: session.live,
        };
      }
      if (name === "terminal_kill") {
        hosts.set(
          project,
          list.filter((item) => item.ptyId !== id),
        );
        return;
      }
      if (name === "terminal_write") return;
      throw new Error("unexpected operation: " + name);
    },
  }));
  mock.module("@/platform/native/invoke", () => ({
    invokeCommand: async () => {
      throw new Error("generic terminal used native compatibility");
    },
  }));
  const { useTerminalStore } = await import("./use-terminal-store");
  const { attachTerminalView } = await import("../lib/output-bus");
  const { writeTerminal } = await import("../api/terminal");
  const target = (path: string) => ({
    scope: "project" as const,
    scopeId: path,
    name: path,
    path,
    secondaryPath: path,
    mcpProjectPath: path,
  });

  for (const [kind, a, b] of [
    ["local", "/a", "/b"],
    ["host", 'svode-remote:["machine","a"]', 'svode-remote:["machine","b"]'],
  ]) {
    test(
      kind + " A to B to A restores output without spawning or killing A again",
      async () => {
        operations.length = 0;
        const state = () => useTerminalStore.getState();
        try {
          await state().switchProject(a);
          await state().togglePanel(target(a));
          const first = state().tabs[0].ptyId!;
          expect(first).toBeTruthy();
          await state().switchProject(b);
          expect(state().tabs).toEqual([]);
          await state().togglePanel(target(b));
          const second = state().tabs[0].ptyId!;
          expect(second).not.toBe(first);
          chunks.get(first)!.push("while detached");
          await state().switchProject(a);
          expect(state().tabs.map((tab) => tab.ptyId)).toEqual([first]);
          let text = "";
          const attachment = attachTerminalView(first, {
            write: (data, done) => {
              text += data;
              done?.();
            },
          });
          expect(text).toBe(a + " outputwhile detached");
          expect(attachment.acceptsInput()).toBe(true);
          await state().togglePanel(target(a));
          expect(
            operations.filter((op) => op.name === "terminal_spawn"),
          ).toHaveLength(2);
          expect(
            operations.filter((op) => op.name === "terminal_kill"),
          ).toHaveLength(0);
          await Promise.all([
            writeTerminal(first, "1"),
            writeTerminal(first, "2"),
          ]);
          expect(
            operations
              .filter((op) => op.name === "terminal_write")
              .map((op) => op.params.data),
          ).toEqual(["1", "2"]);
          attachment.detach();

          await state().closeTab(state().tabs[0].id);
          await state().switchProject(b);
          expect(state().tabs.map((tab) => tab.ptyId)).toEqual([second]);
          expect(hosts.get(a)).toEqual([]);
          expect(hosts.get(b)).toHaveLength(1);
          expect(
            operations
              .filter((op) => op.name === "terminal_kill")
              .map((op) => op.params.ptyId),
          ).toEqual([first]);
        } finally {
          await state().switchProject(null);
        }
      },
    );
  }
}
