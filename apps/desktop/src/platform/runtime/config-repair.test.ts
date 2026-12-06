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
  test("only explicitly opened lease and exact config path", async () => {
    const params = { spacePath: "/one", path: ".svode/config.json" };
    expect(configRepairRequest("git_conflict_file", params)).toBeUndefined();
    const a = await beginConfigRepair("/one", "one");
    expect(configRepairRequest("git_conflict_file", params)).toBeUndefined();
    activateConfigRepair(a);
    expect(configRepairRequest("git_conflict_file", params)).toEqual({
      token: a.token,
      action: { kind: "conflict_file" },
    });
    expect(
      configRepairRequest("git_conflict_file", {
        ...params,
        spacePath: "/two",
      }),
    ).toBeUndefined();
    expect(
      configRepairRequest("git_conflict_file", { ...params, path: "other.md" }),
    ).toBeUndefined();
    expect(configRepairRequest("git_commit_file", params)).toBeUndefined();
    expect(configRepairRequest("git_merge_abort", params)).toBeUndefined();
    expect(
      configRepairRequest("git_inspection_stats", {
        ...params,
        paths: [params.path, "other.md"],
        scope: { kind: "file", path: params.path },
      }),
    ).toBeUndefined();
    expect(
      configRepairRequest("git_inspection_stats", {
        ...params,
        paths: [params.path],
        scope: { kind: "repository", path: "" },
      }),
    ).toBeUndefined();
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
      action: { kind: "resolve", resolution },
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
