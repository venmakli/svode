import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, type ReactNode } from "react";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";

if (process.env.SVODE_CONFIG_REPAIR_FLOW !== "1") {
  test("degraded Resolve uses the complete one-file Changes flow", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CONFIG_REPAIR_FLOW: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = await createTestDom();
  const realSpace = await import("@/features/space");
  const projectPath = "/fixture/QA-Conflict";
  const path = ".svode/config.json";
  const state = {
    activeRootId: "qa-project-conflict",
    activeRootPath: projectPath,
    activeRootDegradedRoute: true,
  };
  mock.module("@/features/space", () => ({
    ...realSpace,
    useSpace: (selector?: (s: typeof state) => unknown) =>
      selector ? selector(state) : state,
    getRootOpeningEpoch: () => 1,
  }));
  // Keep the diff renderer leaf synthetic. Everything that opens the sheet,
  // fetches status and conflict data, maps the wire shape and issues a
  // per-place resolution is the real app/feature/platform stack.
  mock.module("@pierre/diffs/react", () => ({
    UnresolvedFile: ({
      file,
      renderMergeConflictUtility,
    }: {
      file: { contents: string };
      renderMergeConflictUtility: (
        action: { conflictIndex: number },
        getInstance: () => undefined,
      ) => ReactNode;
    }) => (
      <>
        <pre data-conflict-source>{file.contents}</pre>
        {renderMergeConflictUtility({ conflictIndex: 0 }, () => undefined)}
      </>
    ),
    File: ({ file }: { file: { contents: string } }) => (
      <pre>{file.contents}</pre>
    ),
  }));
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { SpaceConfigChanges } = await import("./space-config-changes");
  const { SpaceConfigAlert } = realSpace;
  const m = await import("@/paraglide/messages.js");
  const info: import("@/features/space").SpaceInfo = {
    id: state.activeRootId,
    name: "QA-Conflict",
    path: projectPath,
    description: "",
    icon: "",
    hasSpaces: false,
    hasSchema: false,
    lastOpened: null,
    status: "ready",
    lfsState: "n/a",
    configUnreadable: { kind: "conflict" },
  };
  const ours = '{"name":"QA-Mine","icon":"📁"}';
  const theirs = '{"name":"QA-Incoming","icon":"📁"}';
  const version =
    "d70a63e0f62519115769b926a9736b7b92b4efd362be0189138dbf35ecb30bc3";
  const calls: Array<{ command: string; args: unknown }> = [];
  let resolved = false;
  let failFile = true;
  const token = "config-repair-token";
  mockNativeIpc(
    (command, args) => {
      calls.push({ command, args });
      if (command === "begin_degraded_config_repair") return token;
      if (command === "end_degraded_config_repair") return null;
      if (command !== "degraded_config_repair_call")
        throw new Error(`Unexpected operation: ${command}`);
      const repair = args as {
        token: string;
        operation: string;
        params: { spacePath: string; generation?: string };
      };
      expect(repair.token).toBe(token);
      expect(repair.params.spacePath).toBe(projectPath);
      switch (repair.operation) {
        case "git_status":
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: !resolved,
            hasConflicts: !resolved,
            tracking: null,
            repository: projectPath,
            files: resolved ? [] : [{ path, state: "conflict" }],
            totalFiles: resolved ? 0 : 1,
            omittedFiles: 0,
          };
        case "git_conflict_kinds":
          return resolved ? [] : [{ kind: "text", path }];
        case "git_inspection_stats":
          return {
            generation: repair.params.generation,
            items: [{ path, additions: null, deletions: null }],
          };
        case "git_conflict_file":
          // Explicit Retry must retain the exact repair opening.
          if (failFile) throw new Error("fixture conflict read refused");
          return {
            path,
            kind: "text",
            version,
            content: `<<<<<<< HEAD\n${ours}\n=======\n${theirs}\n>>>>>>> qa-incoming\n`,
            places: {
              type: "places",
              places: [
                { startLine: 0, endLine: 4, ours, theirs, frontmatter: false },
              ],
            },
            ours: true,
            theirs: true,
            binary: false,
            changes: null,
          };
        case "git_resolve_conflict_file":
          resolved = true;
          return { type: "resolved" };
        default:
          throw new Error(`Unexpected repair: ${repair.operation}`);
      }
    },
    { shouldMockEvents: true },
  );
  const button = (label: string) =>
    [...dom.document.querySelectorAll("button")].find(
      (candidate) => candidate.textContent?.trim() === label,
    );
  const settle = async (condition: () => boolean) => {
    for (let attempt = 0; attempt < 100; attempt++) {
      if (condition()) return;
      await act(async () => {
        await new Promise((done) => setTimeout(done, 10));
      });
    }
    throw new Error(
      `Missing state after ${JSON.stringify(calls)}: ${dom.document.body.textContent}`,
    );
  };
  const click = async (element: HTMLElement | undefined) => {
    expect(element).toBeDefined();
    await act(async () => element!.click());
  };

  test("Resolve reads and resolves exact wire conflict in existing Changes, retry retains lease", async () => {
    try {
      const shell = (open: boolean) => (
        <ThemeProvider theme="light" setTheme={() => {}}>
          <TooltipProvider>
            <SpaceConfigChanges />
            {open && <SpaceConfigAlert owner="project" space={info} />}
          </TooltipProvider>
        </ThemeProvider>
      );
      await dom.render(shell(false));
      await dom.render(shell(true));
      await click(button(m.space_config_unreadable_resolve()));
      await settle(
        () =>
          !!button(m.changes_retry()) &&
          dom.document.body.textContent!.includes(m.git_conflict_kind_text()),
      );
      expect(dom.document.body.textContent).toContain(m.changes_load_failed());
      failFile = false;
      await click(button(m.changes_retry()));
      await settle(
        () => !!dom.document.querySelector("[data-conflict-source]"),
      );
      const shown = dom.document.querySelector(
        "[data-conflict-source]",
      )?.textContent;
      expect(shown).toContain(ours);
      expect(shown).toContain(theirs);
      expect(
        dom.document.querySelector('[data-slot="sheet-footer"]'),
      ).toBeNull();
      await click(button(m.changes_conflict_accept_ours()));
      await settle(
        () =>
          resolved &&
          dom.document.body.textContent!.includes(m.changes_clean()),
      );
      const repairs = calls
        .filter(({ command }) => command === "degraded_config_repair_call")
        .map(
          ({ args }) =>
            args as {
              token: string;
              operation: string;
              params: Record<string, unknown>;
            },
        );
      const reads = repairs.filter(
        ({ operation }) => operation === "git_conflict_file",
      );
      expect(reads.length).toBeGreaterThanOrEqual(2);
      expect(reads).toEqual(
        reads.map(() => ({
          token,
          operation: "git_conflict_file",
          params: { spacePath: projectPath, path },
        })),
      );
      expect(
        repairs.filter(
          ({ operation }) => operation === "git_resolve_conflict_file",
        ),
      ).toEqual([
        {
          token,
          operation: "git_resolve_conflict_file",
          params: {
            spacePath: projectPath,
            path,
            resolution: { type: "places", version, choices: ["ours"] },
          },
        },
      ]);
      expect(calls.filter(({ command }) => command.startsWith("git_"))).toEqual(
        [],
      );
      await dom.render(null);
      expect(calls.at(-1)).toEqual({
        command: "end_degraded_config_repair",
        args: { token },
      });
    } finally {
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
