import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";
import { act } from "react";

import type { CollectionActionState } from "@/features/collection";
import { createTestDom } from "@/shared/testing/dom";

import type { RoutineItem } from "../model/types";

// DF-309: a disabled "Run now" in the Routine's top bar says why on hover;
// "Run now" that can run, its pending start and "Open session" say nothing.
// The tooltip portal needs the DOM before Radix loads, so the cases run in
// an isolated process.
if (process.env.SVODE_ROUTINE_RUN_TOOL_DOM !== "1") {
  test("Routine Run now DOM in an isolated process", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_ROUTINE_RUN_TOOL_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const routine: RoutineItem = {
    definition: {
      action: { executor: "", type: "run_agent" },
      body: "Review changes.",
      description: "",
      enabled: null,
      name: "Team review",
      trigger: { type: "manual" },
    },
    definitionPath: ".routines/team-review.md",
    description: "",
    diagnostics: [],
    filename: "team-review.md",
    fingerprint: "fingerprint:1",
    id: "routine:review",
    lastRun: null,
    lastRunAt: null,
    lastRunOrigin: null,
    name: "Team review",
    nextRunAt: null,
    routineId: "routine:review",
    valid: true,
  };
  const activeRun: RoutineItem = {
    ...routine,
    lastRun: {
      active: true,
      agentSessionId: "codex:launch:launch-one",
      launchId: "launch-one",
      refusal: null,
      routineRunId: "run-one",
      sourceSessionId: "session-one",
    },
    lastRunAt: "2026-11-05T10:00:00Z",
    lastRunOrigin: "local",
  };

  test("a disabled Run now shows why on hover and does not run", async () => {
    const m = await messages();
    const reason = m.routines_executor_required();
    await withTool(routine, { reason, status: "disabled" }, async (tool) => {
      const run = tool.button(m.routines_run_now());
      expect(run.disabled).toBe(true);
      expect(run.hasAttribute("title")).toBe(false);

      // The disabled button takes no pointer events: the wrapper is hovered.
      const wrapper = run.parentElement!;
      expect(wrapper.tagName).toBe("SPAN");
      expect(await tool.hover(wrapper)).toBe(reason);
      expect(run.disabled).toBe(true);

      await act(async () => {
        run.click();
      });
      expect(tool.runs).toEqual([]);
    });
  });

  test("Run now that can run, its pending start and Open session show no reason", async () => {
    const m = await messages();
    await withTool(routine, { status: "idle" }, async (tool) => {
      const run = tool.button(m.routines_run_now());
      expect(run.disabled).toBe(false);
      expect(run.parentElement?.hasAttribute("data-routine-run-tool")).toBe(
        true,
      );
      expect(await tool.hover(run)).toBe("");
      await act(async () => {
        run.click();
      });
      expect(tool.runs).toEqual([routine.id]);
    });

    await withTool(routine, { status: "pending" }, async (tool) => {
      const starting = tool.button(m.routines_starting());
      expect(starting.disabled).toBe(true);
      expect(
        starting.parentElement?.hasAttribute("data-routine-run-tool"),
      ).toBe(true);
      expect(await tool.hover(starting)).toBe("");
    });

    await withTool(
      activeRun,
      { reason: m.routines_executor_required(), status: "disabled" },
      async (tool) => {
        const open = tool.button(m.routines_open_session());
        expect(open.disabled).toBe(false);
        expect(await tool.hover(open)).toBe("");
        await act(async () => {
          open.click();
        });
        expect(tool.opened).toEqual([activeRun.lastRun!.agentSessionId]);
        expect(tool.runs).toEqual([]);
      },
    );
  });

  test("before binding no provisional session or second start is available", async () => {
    const m = await messages();
    const starting = {
      ...activeRun,
      lastRun: { ...activeRun.lastRun!, sourceSessionId: null },
    };
    await withTool(starting, { status: "idle" }, async (tool) => {
      expect(tool.button(m.routines_starting()).disabled).toBe(true);
      expect(() => tool.button(m.routines_open_session())).toThrow();
      expect(() => tool.button(m.routines_run_now())).toThrow();
    });
  });

  test("opening a previous session never invokes Run now", async () => {
    const m = await messages();
    const finished = {
      ...activeRun,
      lastRun: { ...activeRun.lastRun!, active: false },
    };
    await withTool(finished, { status: "idle" }, async (tool) => {
      expect(tool.button(m.routines_run_now()).disabled).toBe(false);
      await act(async () => {
        tool.button(m.routines_open_session()).click();
      });
      expect(tool.opened).toEqual([finished.lastRun.agentSessionId]);
      expect(tool.runs).toEqual([]);
    });
  });

  test("restart warning follows only the matching server decision and consumes one explicit confirmation", async () => {
    const m = await messages();
    const dom = await createTestDom();
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const { useRoutineDispatch } =
      await import("../hooks/use-routine-dispatch");
    const { RoutineRestartDialog } = await import("./routine-restart-dialog");
    const { RoutineRunTool } = await import("./routine-run-tool");
    const { setLocale } = await import("@/paraglide/runtime");
    const item = {
      ...activeRun,
      definition: {
        ...activeRun.definition!,
        action: { type: "run_agent" as const, executor: "agent:host" },
      },
      lastRun: { ...activeRun.lastRun!, active: false },
    };
    const calls: Record<string, unknown>[] = [];
    const previous = item.lastRun.routineRunId;
    let code = "invalid_routine";
    mockNativeIpc((operation, args) => {
      if (operation !== "routines_dispatch_manual") return [];
      const request = args as Record<string, unknown>;
      calls.push(request);
      if (request.confirmedPreviousRunId) {
        return {
          status: "blocked",
          code: "fingerprint_conflict",
          message: "stale",
        };
      }
      return {
        status: "blocked",
        code,
        message: "Confirmation required",
        previousRunId: previous,
        routineId: item.routineId,
      };
    });
    function Harness({ current }: { current: RoutineItem }) {
      const dispatch = useRoutineDispatch({
        items: [current],
        owner: {
          ownerKind: "registered_space",
          ownerPath: ".",
          projectPath: "/repo",
          spaceId: "root",
          spacePath: "/repo",
        },
        onOpenSession: () => {
          throw new Error("unexpected navigation");
        },
        refresh: async () => ({
          catalogFingerprint: "catalog",
          refreshedAt: "",
          resolvedOwnerKind: "project",
          ownerPath: ".",
          spaceId: "root",
          diagnostics: [],
          items: [current],
        }),
      });
      const state = dispatch.getRunState(current);
      return (
        <>
          <RoutineRunTool
            item={current}
            runState={state}
            onOpenSession={dispatch.openLastSession}
            onRun={dispatch.run}
          />
          {state.status === "error" && <span>{state.message}</span>}
          {dispatch.confirmation && (
            <RoutineRestartDialog {...dispatch.confirmation} />
          )}
        </>
      );
    }
    const button = (label: string) =>
      Array.from(dom.document.querySelectorAll("button")).find(
        (node) => node.textContent === label,
      )!;
    const dialog = () => dom.document.querySelector('[role="alertdialog"]');
    const click = async (label: string) => {
      const action = button(label);
      await act(async () => {
        action.focus();
        action.click();
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
      return action;
    };
    try {
      await dom.render(<Harness current={item} />);
      await click(m.routines_run_now());
      expect(dialog()).toBeNull();
      code = "confirmation_required";
      const trigger = await click(m.routines_run_now());
      expect(dialog()?.textContent).toContain(m.routines_restart_warning());
      expect(dom.document.activeElement).toBe(button(m.routines_cancel()));
      await act(async () => {
        dom.document.dispatchEvent(
          new dom.document.defaultView!.KeyboardEvent("keydown", {
            key: "Escape",
            bubbles: true,
          }),
        );
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
      expect(dialog()).toBeNull();
      expect(dom.document.activeElement).toBe(trigger);
      await click(m.routines_run_now());
      await click(m.routines_cancel());
      expect(dialog()).toBeNull();
      await click(m.routines_run_now());
      expect(dialog()).not.toBeNull();
      await dom.render(
        <Harness
          current={{
            ...item,
            lastRun: { ...item.lastRun, routineRunId: "newer", active: true },
          }}
        />,
      );
      expect(dialog()).toBeNull();
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
      expect(dom.document.activeElement).toBe(
        button(m.routines_open_session()),
      );
      expect(calls).toHaveLength(4);
      await setLocale("ru", { reload: false });
      await dom.render(<Harness current={item} />);
      expect(dialog()).toBeNull();
      await click("Запустить сейчас");
      expect(dialog()?.textContent).toContain(
        "Прежний агент может ещё работать.",
      );
      expect(dom.document.activeElement).toBe(button("Отмена"));
      const confirm = button("Запустить ещё раз");
      await act(async () => {
        confirm.click();
        confirm.click();
      });
      expect(dialog()).toBeNull();
      expect(calls).toHaveLength(6);
      expect(
        calls
          .slice(0, 5)
          .every((request) => !("confirmedPreviousRunId" in request)),
      ).toBe(true);
      expect(calls[5]).toEqual({
        ...calls[4],
        confirmedPreviousRunId: previous,
      });
      expect(dom.document.body.textContent).toContain(
        m.routines_restart_changed(),
      );
    } finally {
      await setLocale("en", { reload: false });
      clearNativeMocks();
      await dom.dispose();
    }
  });

  async function messages() {
    const { setLocale } = await import("@/paraglide/runtime");
    await setLocale("en", { reload: false });
    return import("@/paraglide/messages.js");
  }

  async function withTool(
    item: RoutineItem,
    runState: CollectionActionState,
    body: (tool: {
      button(label: string): HTMLButtonElement;
      hover(element: Element): Promise<string>;
      opened: string[];
      runs: string[];
    }) => Promise<void>,
  ) {
    const dom = await createTestDom();
    const { RoutineRunTool } = await import("./routine-run-tool");
    const opened: string[] = [];
    const runs: string[] = [];
    try {
      await dom.render(
        <RoutineRunTool
          item={item}
          runState={runState}
          onOpenSession={(target) =>
            opened.push(target.lastRun!.agentSessionId)
          }
          onRun={async (target) => {
            runs.push(target.id);
          }}
        />,
      );
      await body({
        button(label) {
          const found = [...dom.document.querySelectorAll("button")].find(
            (candidate) => candidate.textContent === label,
          );
          if (!found) {
            throw new Error(
              `no button ${label}: ${dom.document.body.innerHTML}`,
            );
          }
          return found;
        },
        async hover(element) {
          await act(async () => {
            element.dispatchEvent(
              new element.ownerDocument.defaultView!.MouseEvent("pointermove", {
                bubbles: true,
              }),
            );
            await new Promise((resolve) => setTimeout(resolve, 10));
          });
          // The tooltip as assistive technology reads it.
          return (
            dom.document.querySelector('[role="tooltip"]')?.textContent ?? ""
          );
        },
        opened,
        runs,
      });
    } finally {
      await dom.dispose();
    }
  }
}
