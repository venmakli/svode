import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import {
  type AgentSetupDto,
  disableAgent,
  enableAgent,
  listAgentSetups,
  removeAgentAdapter,
  updateAgentAdapter,
} from "./agent-setup-api";

test("older host version evidence stays at the setup read boundary", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const windowProperty = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const setup: AgentSetupDto = {
    agent: "codex",
    enabled: true,
    verdict: { state: "supported" },
    installHint: "https://example.test/codex",
    canSignIn: true,
    cli: {
      adapter: "codex",
      status: "ready",
      executablePath: "/bin/codex",
      version: "codex-cli 9.0.0",
      authenticated: true,
      code: null,
      message: null,
    },
    adapter: null,
    cliVersion: { state: "supported" },
  };
  const legacy = {
    ...setup,
    cliRange: { minimum: "0.159.1", testedUpTo: "0.159.3" },
    cliVersion: { state: "untested", testedUpTo: "0.159.3" },
  };
  const refused: AgentSetupDto = {
    ...setup,
    cli: { ...setup.cli, version: "codex-cli 0.150.0" },
    cliVersion: { state: "unsupported", minimum: "0.159.1" },
  };
  mockNativeIpc((command) =>
    command === "agent_setup_list" ? [legacy, setup, refused] : legacy,
  );
  try {
    expect(await listAgentSetups()).toEqual([setup, setup, refused]);
    for (const command of [
      enableAgent,
      disableAgent,
      updateAgentAdapter,
      removeAgentAdapter,
    ]) {
      expect(await command(setup.agent)).toEqual(setup);
    }
  } finally {
    clearNativeMocks();
    if (windowProperty)
      Object.defineProperty(globalThis, "window", windowProperty);
    else Reflect.deleteProperty(globalThis, "window");
    dom.window.close();
  }
});
