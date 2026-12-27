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
  let bounded = false;
  const streams = new Map<
    string,
    { subscription: string; deliver: (message: unknown) => void }
  >();
  const message = (
    id: string,
    writer: { name: string; grant: string | null } | null,
    gap = false,
    after = 0,
  ) => ({
    kind: "snapshot",
    position: chunks.get(id)!.length,
    value: {
      attachmentId: id + "-attachment",
      writer,
      chunks: chunks
        .get(id)!
        .map((data, i) => ({ position: i + 1, data }))
        .filter((chunk) => chunk.position > after),
      channelBacked: bounded,
      live: true,
      gap,
    },
  });
  mock.module("@/platform/runtime/client", () => ({
    invokeRuntimeDeviceCommand: async () => {
      throw new Error("unexpected device runtime command");
    },
    RuntimeCapabilityUnavailableError: Error,
    invokeLinkedSession: async () => {
      throw new Error("Artifact terminal must not use linked-session routing");
    },
    openLinkedSessionStream: async () => {
      throw new Error(
        "Artifact terminal must not attach through linked-session routing",
      );
    },
    openRuntimeStream: async (
      name: string,
      params: Record<string, unknown>,
      deliver: (message: unknown) => void,
    ) => {
      operations.push({ name, params });
      const id = params.ptyId as string;
      if (bounded && streams.size >= 2) throw { class: "transport_busy" };
      const subscription = id + "-subscribe";
      streams.set(id, { subscription, deliver });
      deliver(
        message(
          id,
          { name: "Fixture", grant: id + "-grant" },
          false,
          params.after as number,
        ),
      );
      return subscription;
    },
    invokeRuntime: async (name: string, params: Record<string, unknown>) => {
      operations.push({ name, params });
      const project = params.projectPath as string;
      const list = hosts.get(project) ?? [];
      if (name === "terminal_list") return list;
      if (name === "terminal_unsubscribe") {
        for (const [id, stream] of streams)
          if (stream.subscription === params.subscription) streams.delete(id);
        return;
      }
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
      if (name === "terminal_kill") {
        hosts.set(
          project,
          list.filter((item) => item.ptyId !== id),
        );
        return;
      }
      if (name === "terminal_write" || name === "terminal_resize") return;
      if (name === "terminal_takeover") {
        streams.get(id)!.deliver({
          kind: "delta",
          position: chunks.get(id)!.length + 1,
          value: {
            type: "writer",
            writer: { name: "Fixture", grant: id + "-takeover" },
          },
        });
        return;
      }
      throw new Error("unexpected operation: " + name);
    },
  }));
  mock.module("@/platform/native/invoke", () => ({
    NativeChannel: class {},
    invokeCommand: async () => {
      throw new Error("generic terminal used native compatibility");
    },
  }));
  mock.module("@/platform/runtime/signals", () => ({
    listenProjectConnection: async () => () => {},
    listenRuntimeSpaceRefresh: async () => () => {},
    runtimeSignalConnection: async () => 1,
  }));
  const { useTerminalStore } = await import("./use-terminal-store");
  const { attachTerminalView } = await import("../lib/output-bus");
  const { writeTerminal, resizeTerminal } = await import("../api/terminal");
  const { panelConnection, takePanelControl } =
    await import("../lib/panel-output");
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
          const stream = streams.get(first)!;
          const delayed = writeTerminal(first, "not replayed");
          const delayedResize = resizeTerminal(first, 200, 20);
          stream.deliver({ kind: "reconnecting" });
          await Promise.all([delayed, delayedResize]);
          expect(panelConnection(first)?.phase).toBe("reconnecting");
          expect(panelConnection(first)?.writable).toBe(false);
          const before = operations.filter(
            (op) =>
              op.name === "terminal_write" || op.name === "terminal_resize",
          ).length;
          await writeTerminal(first, "offline");
          await resizeTerminal(first, 200, 20);
          chunks.get(first)!.push("missed");
          stream.deliver(
            message(first, { name: "Other device", grant: null }, true),
          );
          expect(text).toBe(a + " outputwhile detachedmissed");
          expect(panelConnection(first)?.gap).toBe(true);
          expect(panelConnection(first)?.owner).toBe("Other device");
          expect(panelConnection(first)?.writable).toBe(false);
          await writeTerminal(first, "read only");
          await resizeTerminal(first, 200, 20);
          expect(
            operations.filter(
              (op) =>
                op.name === "terminal_write" || op.name === "terminal_resize",
            ),
          ).toHaveLength(before);
          await takePanelControl(first);
          expect(panelConnection(first)?.writable).toBe(true);
          await writeTerminal(first, "allowed");
          expect(operations.at(-1)?.params.grant).toBe(first + "-takeover");
          // Adjacent positions beyond the JS safe-integer range must
          // not collapse into one output or compare as decimal text.
          for (const [position, data] of [
            ["9999999999999999", "x"],
            ["10000000000000000", "y"],
            ["10000000000000001", "z"],
            ["10000000000000001", "duplicate"],
          ]) {
            stream.deliver({ kind: "delta", position, value: { type: "output", data } });
          }
          expect(text.endsWith("xyz")).toBe(true);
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

  test("bounded channel attachments recover on selection without terminating another PTY", async () => {
    bounded = true;
    const state = () => useTerminalStore.getState();
    const project = 'svode-remote:["machine","bounded"]';
    operations.length = 0;
    try {
      await state().switchProject(project);
      await state().createTab(target(project));
      const first = state().tabs[0].ptyId!;
      const firstTab = state().tabs[0].id;
      let seen = "";
      const view = attachTerminalView(first, {
        write(data, done) {
          seen += data;
          done?.();
        },
      });
      await state().createTab(target(project));
      const second = state().tabs[1].ptyId!;
      expect(streams.size).toBe(2);
      await state().createTab(target(project));
      const third = state().tabs[2].ptyId!;
      // The third selected view retries the typed busy response after
      // detaching the other channel views; no PTY gets killed.
      expect(panelConnection(third)?.phase).toBe("connected");
      expect(panelConnection(first)?.phase).toBe("detached");
      expect(panelConnection(second)?.phase).toBe("detached");
      expect(streams.size).toBe(1);
      expect(hosts.get(project)).toHaveLength(3);
      expect(
        operations.filter((op) => op.name === "terminal_kill"),
      ).toHaveLength(0);
      chunks.get(first)!.push("while channel detached");
      // Selecting the existing view resumes from the last position and
      // keeps the original renderer's output instead of duplicating it.
      state().setActiveTab(firstTab);
      for (
        let i = 0;
        i < 100 && panelConnection(first)?.phase !== "connected";
        ++i
      )
        await Bun.sleep(5);
      expect(panelConnection(first)?.phase).toBe("connected");
      expect(seen).toBe(project + " outputwhile channel detached");
      expect(
        operations
          .filter(
            (op) =>
              op.name === "terminal_subscribe" && op.params.ptyId === first,
          )
          .at(-1)?.params.after,
      ).toBe(1);
      expect(hosts.get(project)).toHaveLength(3);
      // On transport refresh, enumerate newly opened host PTYs and retire
      // missing identities without clearing the already rendered console.
      const added = {
        ...hosts.get(project)![0],
        ptyId: "created-by-other-device",
      };
      hosts.get(project)!.push(added);
      chunks.set(added.ptyId, ["host output"]);
      await state().refreshProjectTerminals();
      expect(state().tabs.some((tab) => tab.ptyId === added.ptyId)).toBe(true);
      hosts.set(
        project,
        hosts.get(project)!.filter((terminal) => terminal.ptyId !== first),
      );
      await state().refreshProjectTerminals();
      expect(state().tabs.find((tab) => tab.ptyId === first)?.status).toBe(
        "exited",
      );
      expect(panelConnection(first)?.phase).toBe("exited");
      expect(seen).toBe(project + " outputwhile channel detached");
      view.detach();
    } finally {
      await state().switchProject(null);
      bounded = false;
    }
  });
}
