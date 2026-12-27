import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

if (process.env.SVODE_CONFIG_REPAIR_TEST !== "1") {
  test("one-file repair routing", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CONFIG_REPAIR_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  });
} else {
  const calls: Array<{ command: string; params: Record<string, unknown> }> = [];
  let next = 0;
  mock.module("@/platform/native/invoke", () => ({
    invokeCommand: async (command: string, params: Record<string, unknown>) => {
      calls.push({ command, params });
      if (command === "begin_degraded_config_repair") return `lease-${++next}`;
      if (command === "end_degraded_config_repair") return null;
      throw new Error(`Unexpected native request: ${command}`);
    },
  }));
  const {
    beginConfigRepair,
    activateConfigRepair,
    configRepairRequest,
    endConfigRepair,
  } = await import("./config-repair");
  test("only the active opening forwards Git requests to the repair gate", async () => {
    const params = { spacePath: "/one", path: ".svode/config.json" };
    expect(configRepairRequest("git_conflict_file", params)).toBeUndefined();
    const a = await beginConfigRepair("/one", "one");
    expect(configRepairRequest("git_conflict_file", params)).toBeUndefined();
    activateConfigRepair(a);
    expect(configRepairRequest("git_conflict_file", params)).toEqual({
      token: a.token,
      operation: "git_conflict_file",
      params,
    });
    expect(
      configRepairRequest("git_conflict_file", {
        ...params,
        spacePath: "/two",
      }),
    ).toBeUndefined();
    expect(configRepairRequest("write_page_body", params)).toBeUndefined();
    expect(configRepairRequest("git_commit_file", params)).toEqual({
      token: a.token,
      operation: "git_commit_file",
      params,
    });
    const resolution = {
      type: "places",
      version: "source-generation",
      choices: ["ours"],
    };
    expect(
      configRepairRequest("git_resolve_conflict_file", {
        ...params,
        resolution,
      }),
    ).toEqual({
      token: a.token,
      operation: "git_resolve_conflict_file",
      params: { ...params, resolution },
    });
    const b = await beginConfigRepair("/one", "one");
    activateConfigRepair(b);
    endConfigRepair(a);
    expect(configRepairRequest("git_conflict_file", params)?.token).toBe(
      b.token,
    );
    endConfigRepair(b);
    expect(configRepairRequest("git_conflict_file", params)).toBeUndefined();
    expect(calls.map((call) => call.command)).toEqual([
      "begin_degraded_config_repair",
      "begin_degraded_config_repair",
      "end_degraded_config_repair",
      "end_degraded_config_repair",
    ]);
  });
}
