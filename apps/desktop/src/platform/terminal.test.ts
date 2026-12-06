import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

if (process.env.SVODE_PRIVATE_TERMINAL_PLATFORM_TEST !== "1") {
  test("private sign-in host source and attachment routing", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PRIVATE_TERMINAL_PLATFORM_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  });
} else {
  type Message = import("./terminal").TerminalAttachmentMessage;
  const calls: Array<{ command: string; args: Record<string, unknown> }> = [];
  let send: (message: Message) => void = () => {};
  const projectCalls: typeof calls = [];
  let sendPanel: (message: Message) => void = () => {};
  let completePreparation: ((value: string) => void) | undefined;
  let resolvePreparing: (() => void) | undefined;
  const preparing = new Promise<void>((resolve) => {
    resolvePreparing = resolve;
  });
  let resolveFirst: (() => void) | undefined;
  let markFirstEntered: (() => void) | undefined;
  const firstEntered = new Promise<void>((resolve) => {
    markFirstEntered = resolve;
  });
  mock.module("@/platform/native/invoke", () => ({
    NativeChannel: class {
      constructor(readonly onmessage: (message: Message) => void) {}
    },
    invokeCommand: async (command: string, args: Record<string, unknown>) => {
      calls.push({ command, args });
      if (command === "agent_setup_sign_in")
        return {
          ptyId: "private",
          hostInstanceId: "instance-a",
          cwd: "/home/test",
          shell: "sh",
          cols: 80,
          rows: 25,
        };
      if (command === "agent_setup_sign_in_attach") {
        send = (args.channel as { onmessage: (message: Message) => void })
          .onmessage;
        send({
          kind: "snapshot",
          position: 4,
          value: {
            attachmentId: "attachment",
            writer: { name: "local", grant: "grant-a" },
            chunks: [],
            live: true,
            gap: false,
          },
        });
        return "subscription";
      }
      if (command === "agent_setup_sign_in_control") {
        const control = args.control as { type: string; data?: string };
        if (control.type === "write" && control.data === "first") {
          await new Promise<void>((resolve) => {
            resolveFirst = resolve;
            markFirstEntered?.();
          });
        }
        return null;
      }
      if (command === "agent_setup_sign_in_detach") return null;
      throw new Error(`Unexpected native compatibility fallback: ${command}`);
    },
  }));
  mock.module("@/platform/runtime/client", () => ({
    invokeRuntimeDeviceCommand: async (
      name: string,
      params: Record<string, unknown>,
    ) => (await import("@/platform/native/invoke")).invokeCommand(name, params),
    invokeLinkedSession: () => {
      throw new Error("wrong source");
    },
    invokeRuntime: async (command: string, args: Record<string, unknown>) => {
      projectCalls.push({ command, args });
      if (command === "terminal_prepare_paths") {
        return new Promise<string>((resolve) => {
          completePreparation = resolve;
          resolvePreparing?.();
        });
      }
      if (command === "terminal_prepare_resource_paths") return "'resource'";
      if (
        [
          "terminal_write",
          "terminal_resize",
          "terminal_kill",
          "terminal_unsubscribe",
        ].includes(command)
      )
        return null;
      throw new Error(`Unexpected project operation: ${command}`);
    },
    openLinkedSessionStream: () => {
      throw new Error("wrong source");
    },
    openRuntimeStream: async (
      command: string,
      args: Record<string, unknown>,
      callback: (message: Message) => void,
    ) => {
      projectCalls.push({ command, args });
      expect(command).toBe("terminal_subscribe");
      sendPanel = callback;
      callback({
        kind: "snapshot",
        position: 3,
        value: {
          attachmentId: "panel-attachment",
          writer: { name: "local", grant: "panel-grant-a" },
          chunks: [],
          live: true,
          gap: false,
        },
      });
      return "panel-subscription";
    },
    RuntimeCapabilityUnavailableError: Error,
  }));
  mock.module("@/platform/runtime/signals", () => ({
    runtimeSignalConnection: async () => 1,
    listenScopedSignal: async () => () => {},
  }));
  const { signInAgent } = await import("./agent-setup/agent-setup-api");
  const terminal = await import("./terminal");
  test("capture own instance, ordered grant input, fence old writer, explicit close", async () => {
    const session = await signInAgent("codex");
    const id = session.ptyId;
    expect(terminal.isHostedPrivateSignInTerminal(id)).toBe(true);
    await terminal.writeTerminal(id, "before-grant");
    expect(calls).toHaveLength(1);
    await terminal.openTerminalAttachment(id, 0, () => {});
    expect(calls[1]?.args.hostInstanceId).toBe("instance-a");
    const first = terminal.writeTerminal(id, "first");
    const second = terminal.writeTerminal(id, "second");
    await firstEntered;
    expect(
      calls.filter((call) => call.command === "agent_setup_sign_in_control"),
    ).toHaveLength(1);
    send({
      kind: "delta",
      position: 5,
      value: { type: "writer", writer: { name: "local", grant: null } },
    });
    resolveFirst?.();
    await Promise.all([first, second]);
    expect(
      calls.filter((call) => call.command === "agent_setup_sign_in_control"),
    ).toHaveLength(1);
    await terminal.resizeTerminal(id, 70, 20);
    expect(
      calls.filter((call) => call.command === "agent_setup_sign_in_control"),
    ).toHaveLength(1);
    await expect(
      terminal.prepareTerminalPaths(id, ["/tmp/file"]),
    ).rejects.toThrow();
    send({
      kind: "delta",
      position: 6,
      value: { type: "writer", writer: { name: "local", grant: "grant-b" } },
    });
    await terminal.writeTerminal(id, "third");
    expect(calls.at(-1)?.args).toEqual({
      ptyId: id,
      hostInstanceId: "instance-a",
      control: { type: "write", grant: "grant-b", data: "third" },
    });
    await terminal.killTerminal(id);
    expect(calls.slice(-2).map((call) => call.command)).toEqual([
      "agent_setup_sign_in_control",
      "agent_setup_sign_in_detach",
    ]);
    expect(terminal.isHostedPrivateSignInTerminal(id)).toBe(false);
  });

  test("addressed panels use only the current project stream and input grant for drops and controls", async () => {
    const id = "issued-project-pty";
    const projectPath = "/local/project";
    const nativeBefore = calls.length;
    terminal.bindTerminalProject(id, projectPath, "old-linked-lease");
    terminal.bindTerminalProject(id, projectPath);
    await expect(
      terminal.prepareTerminalPaths(id, ["/tmp/device"]),
    ).rejects.toThrow();
    expect(projectCalls).toHaveLength(0);
    await terminal.openTerminalAttachment(id, 0, () => {});
    const first = terminal.captureTerminalInput(id);
    expect(first()).toBe(true);
    const quote = terminal.prepareTerminalPaths(id, ["/tmp/device"]);
    const rejection = quote.then(
      () => null,
      (error: unknown) => error,
    );
    await preparing;
    expect(projectCalls.at(-1)).toEqual({
      command: "terminal_prepare_paths",
      args: { projectPath, ptyId: id, paths: ["/tmp/device"] },
    });
    sendPanel({
      kind: "delta",
      position: 4,
      value: { type: "writer", writer: { name: "other", grant: null } },
    });
    sendPanel({
      kind: "delta",
      position: 5,
      value: {
        type: "writer",
        writer: { name: "local", grant: "panel-grant-b" },
      },
    });
    expect(first()).toBe(false);
    completePreparation?.("'/tmp/device'");
    expect(await rejection).toBeInstanceOf(Error);
    const current = terminal.captureTerminalInput(id);
    expect(current()).toBe(true);
    const resource = {
      version: 1 as const,
      kind: "file" as const,
      projectPath,
      spacePath: projectPath,
      relativePath: "resource",
    };
    await expect(
      terminal.prepareTerminalResourcePaths(id, [
        { ...resource, projectPath: "/foreign/project" },
      ]),
    ).rejects.toThrow();
    expect(await terminal.prepareTerminalResourcePaths(id, [resource])).toBe(
      "'resource'",
    );
    await terminal.writeTerminal(id, "owned input");
    await terminal.resizeTerminal(id, 96, 32);
    expect(projectCalls.slice(-2)).toEqual([
      {
        command: "terminal_write",
        args: {
          projectPath,
          ptyId: id,
          grant: "panel-grant-b",
          data: "owned input",
        },
      },
      {
        command: "terminal_resize",
        args: {
          projectPath,
          ptyId: id,
          grant: "panel-grant-b",
          cols: 96,
          rows: 32,
        },
      },
    ]);
    // A catalogue rebind to another display alias must not retarget an
    // existing attachment or its pending grant.
    terminal.bindTerminalProject(id, "/local/alias");
    expect(current()).toBe(false);
    await terminal.writeTerminal(id, "stale-alias");
    expect(projectCalls.at(-1)?.command).toBe("terminal_resize");
    await terminal.detachPanelRoute(id);
    expect(projectCalls.at(-1)).toEqual({
      command: "terminal_unsubscribe",
      args: { projectPath, subscription: "panel-subscription" },
    });
    terminal.bindTerminalProject(id, projectPath);
    await terminal.writeTerminal(id, "detached");
    await terminal.resizeTerminal(id, 64, 24);
    expect(projectCalls.at(-1)?.command).toBe("terminal_unsubscribe");
    await terminal.killTerminal(id);
    expect(projectCalls.at(-1)).toEqual({
      command: "terminal_kill",
      args: { projectPath, ptyId: id },
    });
    await expect(
      terminal.prepareTerminalPaths("unknown", ["/tmp/file"]),
    ).rejects.toThrow();
    await expect(terminal.killTerminal("unknown")).rejects.toThrow();
    expect(calls).toHaveLength(nativeBefore);
  });
  test("linked private sign-in carries only the exact captured source", async () => {
    const before = calls.length;
    await expect(signInAgent("codex", {lease:"stale"})).rejects.toBeDefined();
    expect(calls.length).toBe(before);
    const source={lease:"linked",projectPath:"/local-copy",participantId:"owner-a",instanceId:"instance-a"};
    await signInAgent("codex", source);
    expect(calls.at(-1)).toEqual({command:"agent_setup_sign_in",args:{agent:"codex",source}});
  });

}
