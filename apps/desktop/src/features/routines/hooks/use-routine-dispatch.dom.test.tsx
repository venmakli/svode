import { expect, test } from "bun:test";
import { act, useEffect } from "react";

import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";

import type { RoutineItem } from "../model/types";
import { useRoutineDispatch } from "./use-routine-dispatch";

const routine: RoutineItem = {
  definition: {
    action: { executor: "", type: "run_agent" },
    body: "",
    description: "",
    enabled: null,
    name: "New routine",
    trigger: { type: "manual" },
  },
  definitionPath: ".routines/new-routine.md",
  description: "",
  diagnostics: [],
  filename: "new-routine.md",
  fingerprint: "fingerprint:new",
  id: "routine:new",
  lastRun: null,
  lastRunAt: null,
  lastRunOrigin: null,
  name: "New routine",
  nextRunAt: null,
  routineId: "routine:new",
  valid: true,
};

test("a valid Routine without an executor cannot be run, with the reason", async () => {
  const { setLocale } = await import("@/paraglide/runtime");
  await setLocale("en", { reload: false });
  const dom = await createTestDom();
  mockNativeIpc(() => []);
  const handle: { current: ReturnType<typeof useRoutineDispatch> | null } = {
    current: null,
  };
  function Harness() {
    const dispatch = useRoutineDispatch({
      onOpenSession: () => undefined,
      owner: {
        ownerKind: "registered_space",
        ownerPath: "/repo",
        projectPath: "/repo",
        spaceId: "root",
        spacePath: "/repo",
      },
    });
    useEffect(() => {
      handle.current = dispatch;
    });
    return null;
  }
  try {
    await dom.render(<Harness />);
    expect(handle.current!.getRunState(routine)).toEqual({
      reason: "Choose an executor to run the routine.",
      status: "disabled",
    });
    let refused: unknown = null;
    await handle.current!.run(routine).catch((error: unknown) => {
      refused = error;
    });
    expect((refused as Error).message).toBe(
      "Choose an executor to run the routine.",
    );
  } finally {
    clearNativeMocks();
    await dom.dispose();
  }
});

test("definition-only host permits editing but refuses run without issuing a dispatch", async () => {
  const { setLocale } = await import("@/paraglide/runtime");
  await setLocale("en", { reload: false });
  const dom = await createTestDom();
  const commands: string[] = [];
  mockNativeIpc((command) => {
    commands.push(command);
    return [];
  });
  const handle: { current: ReturnType<typeof useRoutineDispatch> | null } = {
    current: null,
  };
  function Harness() {
    const dispatch = useRoutineDispatch({
      executionAvailable: false,
      onOpenSession: () => undefined,
      owner: {
        ownerKind: "registered_space",
        ownerPath: ".",
        projectPath: "svode-remote:fixture",
        spaceId: "root",
        spacePath: "svode-remote:fixture",
      },
    });
    useEffect(() => {
      handle.current = dispatch;
    });
    return null;
  }
  try {
    await dom.render(<Harness />);
    const item = {
      ...routine,
      definition: {
        ...routine.definition!,
        action: { type: "run_agent" as const, executor: "agent:host" },
      },
    };
    expect(handle.current!.getRunState(item)).toEqual({
      reason:
        "Routine definitions can be edited here. Execution and automatic-run settings are not available on this runtime yet.",
      status: "disabled",
    });
    await expect(handle.current!.run(item)).rejects.toThrow(
      "Execution and automatic-run settings",
    );
    expect(commands).not.toContain("routines_dispatch_manual");
  } finally {
    clearNativeMocks();
    await dom.dispose();
  }
});

test("one request across both actions, followed by the server's original turn and refreshed outcome", async () => {
  const { setLocale } = await import("@/paraglide/runtime");
  await setLocale("en", { reload: false });
  const dom = await createTestDom();
  const item: RoutineItem = {
    ...routine,
    definition: {
      ...routine.definition!,
      action: { type: "run_agent", executor: "agent:host" },
    },
  };
  const lastRun = {
    active: true,
    agentSessionId: "catalog",
    launchId: "launch",
    refusal: null,
    routineRunId: "first",
    sourceSessionId: "bound",
  };
  let refreshed = { ...item, lastRun };
  let calls = 0;
  let refreshes = 0;
  const opened: string[] = [];
  mockNativeIpc((command) => {
    if (command !== "routines_dispatch_manual") return [];
    calls++;
    if (calls === 2) return { status: "blocked", message: "New refusal" };
    return { status: "focused", ...lastRun };
  });
  let handle!: ReturnType<typeof useRoutineDispatch>;
  function Harness() {
    const dispatch = useRoutineDispatch({
      onOpenSession: (target) => opened.push(target.sessionId),
      owner: {
        ownerKind: "registered_space",
        ownerPath: ".",
        projectPath: "/repo",
        spaceId: "root",
        spacePath: "/repo",
      },
      refresh: async () => ({
        catalogFingerprint: String(++refreshes),
        refreshedAt: "",
        resolvedOwnerKind: "project",
        ownerPath: ".",
        spaceId: "root",
        diagnostics: [],
        items: [refreshed],
      }),
    });
    useEffect(() => {
      handle = dispatch;
    });
    return null;
  }
  try {
    await dom.render(<Harness />);
    await act(async () => {
      await Promise.all([handle.run(item), handle.run(item)]);
    });
    expect(calls).toBe(1);
    expect(opened).toEqual(["catalog"]);
    const starting = {
      ...item,
      lastRun: { ...lastRun, sourceSessionId: null },
    };
    expect(handle.getRunState(starting).status).toBe("pending");
    handle.openLastSession(starting);
    await handle.run(starting);
    await handle.run(refreshed);
    expect(calls).toBe(1);
    expect(opened).toEqual(["catalog"]);
    const unresolved = { ...lastRun, active: false, awaitingOutcome: true };
    expect(handle.getRunState({ ...item, lastRun: unresolved }).status).toBe(
      "disabled",
    );
    refreshed = { ...item, lastRun: { ...lastRun, active: false } };
    expect(handle.getRunState(refreshed).status).toBe("idle");
    await act(async () => {
      await expect(handle.run(refreshed)).rejects.toThrow("New refusal");
    });
    expect(handle.getRunState(refreshed)).toEqual({
      status: "error",
      message: "New refusal",
    });
    refreshed = {
      ...item,
      lastRun: { ...lastRun, active: false, routineRunId: "later" },
    };
    expect(handle.getRunState(refreshed).status).toBe("idle");
    await act(async () => {
      await handle.run({
        ...refreshed,
        lastRun: { ...refreshed.lastRun, failure: "agent" },
      });
    });
    expect(calls).toBe(3);
    expect(refreshes).toBe(3);
    expect(opened).toEqual(["catalog"]);
  } finally {
    clearNativeMocks();
    await dom.dispose();
  }
});
