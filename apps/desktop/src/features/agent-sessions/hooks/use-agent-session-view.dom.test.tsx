import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { useStore } from "zustand";
import { createTestDom } from "@/shared/testing/dom";
import {
  createAgentSessionCatalogStore,
  type AgentSessionCatalogState,
  type AgentSessionCatalogStore,
} from "../model/catalog-store";
import { fakeCatalogApi, listedSession, listResult } from "../model/testing/catalog";

if (process.env.SVODE_SESSION_VIEW_DOM !== "1") {
  test("Routine target admission and cancellation", () => {
    const child = spawnSync(process.execPath, ["test", fileURLToPath(import.meta.url)], {
      env: { ...process.env, SVODE_SESSION_VIEW_DOM: "1" },
      encoding: "utf8",
    });
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  let store: AgentSessionCatalogStore;
  const runtime = { available: true, pending: false, epoch: 1 };
  mock.module("./use-agent-session-catalog", () => ({
    useAgentSessionCatalog: <T,>(select: (state: AgentSessionCatalogState) => T) =>
      useStore(store, select),
  }));
  mock.module("./use-session-runtime", () => ({ useSessionRuntime: () => runtime }));
  const { useAgentSessionView } = await import("./use-agent-session-view");

  for (const change of [
    "disconnect", "owner", "project", "target", "close", "ordinary session",
  ]) {
    test(`an open session drops the old Routine lookup on ${change}`, async () => {
      const dom = await createTestDom();
      const api = fakeCatalogApi();
      const sessionId = "codex:run";
      const routine = {
        projectPath: "/project",
        routineRunId: "run",
        ownerKind: "registered_space" as const,
        ownerPath: ".",
        spaceId: "root",
      };
      let owner = { machineId: "machine", participantId: "one" };
      const row = listedSession({ id: sessionId, title: "Original", owner });
      api.listed = [row];
      api.list = async () => ({ ...listResult(api.listed), owner });
      const old = Promise.withResolvers<void>();
      const next = Promise.withResolvers<void>();
      let reads = 0;
      api.refresh = async () => {
        const source = owner;
        const first = ++reads === 1;
        await (first ? old : next).promise;
        return {
          ...listResult([{ ...row, owner: source, title: first ? "Late" : "Verified" }]),
          owner: source,
        };
      };
      store = createAgentSessionCatalogStore(api);
      store.getState().setProject(routine.projectPath);
      Object.assign(runtime, { available: true, pending: false, epoch: 1 });
      let open = true;
      let id = sessionId;
      function Probe() {
        const view = useAgentSessionView({
          sessionId: id,
          launchId: "launch",
          routine: change === "ordinary session" || id !== sessionId ? undefined : { ...routine },
        }, { chatOpen: open });
        return view.session?.title ?? (view.checking ? "Checking" : "Gone");
      }
      const shown = () => dom.document.body.textContent;
      const reload = () => act(async () => store.getState().load());
      try {
        await dom.render(<Probe />);
        expect(shown()).toBe("Original");
        api.listed = [];
        await reload();
        await dom.render(<Probe />);
        if (change === "ordinary session") {
          expect(shown()).toBe("Gone");
          expect(reads).toBe(0);
          return;
        }
        expect(shown()).toBe("Original");
        expect(reads).toBe(1);
        if (change === "owner") {
          owner = { ...owner, participantId: "two" };
          await reload();
        } else if (change === "project") {
          await act(async () => store.getState().setProject("/another-copy"));
        } else if (change === "disconnect") {
          runtime.available = false;
          runtime.pending = true;
          await dom.render(<Probe />);
          await reload();
          expect(shown()).toBe("Checking");
          expect(reads).toBe(1);
          runtime.available = true;
          runtime.pending = false;
          runtime.epoch++;
        } else if (change === "close") {
          open = false;
        } else {
          id = "codex:another";
        }
        await dom.render(<Probe />);
        const recheck = change === "disconnect" || change === "owner";
        expect(shown()).toBe(recheck ? "Checking" : "Gone");
        await act(async () => old.resolve());
        expect(store.getState().sessions).toEqual([]);
        expect(reads).toBe(recheck ? 2 : 1);
        await act(async () => next.resolve());
        expect(shown()).toBe(recheck ? "Verified" : "Gone");
      } finally {
        await dom.dispose();
      }
    });
  }
}
