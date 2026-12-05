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
    invokeRuntime: () => {
      throw new Error("wrong source");
    },
    openLinkedSessionStream: () => {
      throw new Error("wrong source");
    },
    openRuntimeStream: () => {
      throw new Error("wrong source");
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
}
