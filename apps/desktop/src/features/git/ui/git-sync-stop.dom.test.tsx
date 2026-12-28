import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";
import type { SyncResultDto } from "@/platform/git/git-types";
import {
  clearNativeMocks,
  emitNativeTestEvent,
  mockNativeIpc,
} from "@/platform/native/testing";

if (process.env.SVODE_SYNC_STOP_DOM !== "1") {
  test("Git sync Dialog shows an unfinished Git operation in its slot", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_SYNC_STOP_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 20000);
} else {
  const space = {
    activeRootPath: "/project",
    rootSpaces: [],
    spaces: [{ id: "space", path: "/project/space", name: "Space" }],
    fileTrees: {
      space: [
        {
          path: "tasks",
          title: "Задачи",
          children: [],
        },
      ],
    },
  };
  mock.module("@/features/space", () => ({
    selectActiveSpacePath: () => "/project/space",
    useSpace: (select: (value: typeof space) => unknown) => select(space),
  }));

  const path = "/project/space";
  const project = JSON.stringify([space.activeRootPath, null]);
  const longPage = `${"Очень длинное название страницы ".repeat(6)}.md`;
  let preflight: unknown = null;
  let syncReport: unknown = null;
  let syncFailure: unknown = null;
  const commands: string[] = [];
  const syncArgs: unknown[] = [];

  function mockGit(
    snapshot: (spacePath: string) => unknown = () => null,
    hasRemote = true,
  ) {
    mockNativeIpc(
      async (command, args) => {
        commands.push(command);
        if (command === "git_auto_version")
          return snapshot((args as { spacePath: string }).spacePath);
        if (command === "git_sync") syncArgs.push(args);
        if (command === "git_get_user_policy") return { autoSync: false };
        if (command === "git_get_remote")
          return hasRemote ? "https://example.test/space.git" : null;
        if (command === "git_publication_status") return null;
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: path,
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_sync_preflight") return preflight;
        if (command === "git_sync") {
          if (syncFailure) throw syncFailure;
          return syncReport;
        }
        if (command === "git_fetch_status" || command === "git_status")
          return { branch: "main", ahead: 1, behind: 2, files: [] };
        if (command === "git_unpushed_commits") return [];
        throw new Error(command);
      },
      { shouldMockEvents: true },
    );
  }

  const settle = () =>
    act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 30));
    });

  test("merge in progress replaces the error slot and hides Sync", async () => {
    const dom = await createTestDom();
    mockGit();
    preflight = {
      type: "conflict",
      files: [
        longPage,
        "order.json",
        "Removed.md",
        "tasks/schema.yaml",
        ".svode/config.json",
      ],
      kinds: [
        { path: longPage, kind: "page_text" },
        { path: "order.json", kind: "text" },
        { path: "Removed.md", kind: "modify_delete" },
        { path: "tasks/schema.yaml", kind: "text" },
        { path: ".svode/config.json", kind: "text" },
      ],
    };
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const m = await import("@/paraglide/messages.js");
    const previousLocale = getLocale();
    const opened: unknown[] = [];
    const files: unknown[] = [];
    const { registerConflictNavigation } =
      await import("../model/conflict-navigation");
    const unregister = registerConflictNavigation({
      openFile: (target) => files.push(target),
      openPage: () => {},
    });
    try {
      for (const locale of ["en", "ru"] as const) {
        await setLocale(locale, { reload: false });
        // A stale sync error must not compete with the stop for focus.
        useGitStore.getState().setSyncError(path, "git pull failed");
        await dom.render(
          <TooltipProvider>
            <GitSyncStatusWidget
              key={locale}
              repositoryPath={path}
              onOpenPage={(target) => opened.push(target)}
            />
          </TooltipProvider>,
        );
        await settle();
        const control = dom.document.querySelector<HTMLButtonElement>(
          "[data-repository-control]",
        )!;
        expect(
          control
            .getAttribute("aria-label")
            ?.includes(m.git_sync_stop_conflict_title()),
        ).toBe(true);
        await act(async () => {
          control.click();
        });
        await settle();
        const dialog =
          dom.document.querySelector<HTMLElement>("[role=dialog]")!;
        const slot = dialog.querySelector<HTMLElement>(
          "[data-git-sync-stop=conflict]",
        )!;
        expect(!!slot).toBe(true);
        expect(slot.className.includes("text-destructive")).toBe(false);
        expect(dialog.querySelectorAll("[role=alert]").length).toBe(1);
        expect(
          slot.textContent?.includes(m.git_sync_stop_conflict_title()),
        ).toBe(true);
        expect(
          slot.textContent?.includes(m.git_sync_stop_conflict_description()),
        ).toBe(true);
        const list = slot.querySelector<HTMLElement>("ul")!;
        expect(list.getAttribute("aria-label")).toBe(
          m.git_sync_stop_conflict_files(),
        );
        expect(list.className?.includes("max-h-40")).toBe(true);
        expect(list.className?.includes("overflow-y-auto")).toBe(true);
        const rows = Array.from(list.querySelectorAll("li"));
        expect(rows.length).toBe(5);
        // Each row: its name, its kind and «Разрешить» by the kind.
        const name = rows[0].querySelector<HTMLElement>(".truncate")!;
        expect(name.title).toBe(longPage);
        expect(name.textContent).toBe(longPage);
        expect(
          rows[0].textContent?.includes(m.git_conflict_kind_page_text()),
        ).toBe(true);
        const pageLink = rows[0].querySelector<HTMLButtonElement>(
          "[data-git-conflict-resolve]",
        )!;
        expect(pageLink.textContent).toBe(m.git_sync_stop_resolve());
        expect(pageLink.getAttribute("aria-label")).toBe(
          m.git_sync_stop_resolve_path({ name: longPage }),
        );
        expect(rows[1].textContent?.includes(m.git_conflict_kind_text())).toBe(
          true,
        );
        expect(
          rows[2].textContent?.includes(m.git_conflict_kind_modify_delete()),
        ).toBe(true);
        // A Collection schema is named by its Collection.
        expect(
          rows[3].textContent?.includes(
            m.git_conflict_name_schema({ name: "Задачи" }),
          ),
        ).toBe(true);
        // Files open "Changes", the project config too: it is chosen by places.
        for (const row of rows.slice(1))
          expect(!!row.querySelector("[data-git-conflict-resolve]")).toBe(true);
        // The stop takes the body of the Dialog; Sync is hidden in the footer.
        expect(dialog.querySelector("[data-git-sync-incoming]")).toBe(null);
        expect(
          Array.from(dialog.querySelectorAll("button")).some(
            (button) => button.textContent === m.git_sync_action(),
          ),
        ).toBe(false);

        pageLink.focus();
        expect(dom.document.activeElement).toBe(pageLink);
        await act(async () => {
          pageLink.click();
        });
        await settle();
        expect(opened.at(-1)).toEqual({
          spacePath: path,
          repositoryPath: path,
          path: longPage,
        });
        expect(dom.document.querySelector("[role=dialog]")).toBe(null);

        // «Разрешить» of a file opens "Changes" at it and closes the Dialog.
        await act(async () => {
          control.click();
        });
        await settle();
        await act(async () => {
          dom.document
            .querySelectorAll<HTMLButtonElement>(
              "[data-git-conflict-resolve]",
            )[1]
            .click();
        });
        await settle();
        expect(files.at(-1)).toEqual({ spacePath: path, path: "order.json" });
        expect(dom.document.querySelector("[role=dialog]")).toBe(null);

        // The project config opens "Changes" at it the same way.
        await act(async () => {
          control.click();
        });
        await settle();
        await act(async () => {
          dom.document
            .querySelector<HTMLButtonElement>(
              '[data-git-conflict-path=".svode/config.json"] [data-git-conflict-resolve]',
            )!
            .click();
        });
        await settle();
        expect(files.at(-1)).toEqual({
          spacePath: path,
          path: ".svode/config.json",
        });
        await dom.render(null);
      }
    } finally {
      unregister();
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
      await setLocale(previousLocale, { reload: false });
    }
  });

  test("another operation is named and Svode does not continue it", async () => {
    const dom = await createTestDom();
    mockGit();
    preflight = { type: "operationInProgress", operation: "cherry_pick" };
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const m = await import("@/paraglide/messages.js");
    try {
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      await act(async () => {
        dom.document
          .querySelector<HTMLButtonElement>("[data-repository-control]")!
          .click();
      });
      await settle();
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      const slot = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=operation]",
      )!;
      expect(
        slot.textContent?.includes(
          m.git_sync_stop_operation_title({ operation: "cherry-pick" }),
        ),
      ).toBe(true);
      expect(
        slot.textContent?.includes(m.git_sync_stop_operation_actions()),
      ).toBe(true);
      // Its actions are in the footer; nothing continues the operation.
      expect(slot.querySelector("button, ul")).toBe(null);
      expect(
        Array.from(dialog.querySelectorAll("button")).some(
          (button) => button.textContent === m.git_sync_action(),
        ),
      ).toBe(false);

      // Finished from a terminal: Git no longer reports it, and the commit
      // Svode observes outside it ends the stop.
      preflight = null;
      const { emitNativeTestEvent: emit } =
        await import("@/platform/native/testing");
      await act(async () => {
        await emit("git:committed", { spacePath: path });
      });
      await settle();
      expect(dialog.querySelector("[data-git-sync-stop]")).toBe(null);
      expect(path in useGitStore.getState().syncStop).toBe(false);
    } finally {
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("conflicted files without an operation show where the local version went, with no cancel", async () => {
    const dom = await createTestDom();
    mockGit();
    preflight = {
      type: "unmergedFiles",
      files: ["q.md", "order.json"],
      kinds: [
        { path: "q.md", kind: "page_text" },
        { path: "order.json", kind: "text" },
      ],
    };
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { syncSpace } = await import("../api/git-actions");
    const m = await import("@/paraglide/messages.js");
    try {
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      await act(async () => {
        dom.document
          .querySelector<HTMLButtonElement>("[data-repository-control]")!
          .click();
      });
      await settle();
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      const slot = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=unmerged]",
      )!;
      expect(
        slot.textContent?.includes(m.git_sync_stop_unmerged_description()),
      ).toBe(true);
      expect(
        slot.textContent?.includes(m.git_sync_stop_conflict_description()),
      ).toBe(false);
      const rows = Array.from(slot.querySelectorAll("li"));
      expect(rows.map((row) => row.textContent)).toEqual([
        `q.md${m.git_conflict_kind_page_text()}${m.git_sync_stop_resolve()}`,
        // Without the app shell "Changes" cannot open, so files have no action.
        `order.json${m.git_conflict_kind_text()}`,
      ]);
      // Neither Sync nor any other action: the stash is left to the user.
      const buttons = Array.from(dialog.querySelectorAll("button")).map(
        (button) => button.textContent,
      );
      expect(buttons.includes(m.git_sync_action())).toBe(false);
      expect(
        Array.from(dialog.querySelectorAll("button[data-variant=destructive]"))
          .length,
      ).toBe(0);

      syncReport = { type: "unmergedFiles", files: ["q.md"] };
      expect(await syncSpace(path)).toEqual({
        type: "UnmergedFiles",
        files: ["q.md"],
        kinds: [],
      });
      expect(useGitStore.getState().syncStop[path]).toEqual({
        kind: "unmerged",
        files: ["q.md"],
        kinds: [],
      });
      expect(path in useGitStore.getState().syncError).toBe(false);
    } finally {
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("sync attempts and background outcomes set and clear the stop", async () => {
    const dom = await createTestDom();
    mockGit();
    const { useGitStore } = await import("../model/git-store");
    const { syncSpace } = await import("../api/git-actions");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    try {
      syncReport = { type: "operationInProgress", operation: "rebase" };
      expect(await syncSpace(path)).toEqual({
        type: "OperationInProgress",
        operation: "rebase",
        step: null,
        files: [],
        kinds: [],
      });
      expect(useGitStore.getState().syncStop[path]).toEqual({
        kind: "operation",
        operation: "rebase",
        step: null,
        files: [],
        kinds: [],
      });
      expect(path in useGitStore.getState().syncError).toBe(false);

      recordGitOperationOutcome({
        repository: path,
        active: false,
        report: { type: "conflict", files: ["Page.md"] },
        error: null,
      });
      expect(useGitStore.getState().syncStop[path]).toEqual({
        kind: "conflict",
        files: ["Page.md"],
        kinds: [],
        service: [],
      });
      expect(path in useGitStore.getState().syncError).toBe(false);

      // A background sync skipped by policy says nothing about the operation.
      recordGitOperationOutcome({
        repository: path,
        active: false,
        report: { type: "noRemote" },
        error: null,
      });
      expect(useGitStore.getState().syncStop[path]?.kind).toBe("conflict");

      syncReport = { type: "success", publishedHead: "abc" };
      expect((await syncSpace(path)).type).toBe("Success");
      expect(path in useGitStore.getState().syncStop).toBe(false);
    } finally {
      useGitStore.getState().clear(path);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("the publication guard stops only publication and names the file and commit", async () => {
    const dom = await createTestDom();
    mockGit();
    preflight = null;
    const commit = "0123456789abcdef0123456789abcdef01234567";
    const guard = {
      kind: "git_publication_blocked",
      repository: path,
      reason: "content",
      path: "Задачи/schema.yaml",
      commit,
      finding: "conflict_markers",
    };
    const stop = {
      kind: "publication" as const,
      path: "Задачи/schema.yaml",
      commit,
      finding: "conflict_markers" as const,
    };
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { syncSpace } = await import("../api/git-actions");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    const m = await import("@/paraglide/messages.js");
    try {
      syncFailure = guard;
      expect(await syncSpace(path)).toEqual({
        type: "Failed",
        message: m.git_publication_content_blocked({
          reason: m.git_sync_stop_publication_markers(),
          path: "Задачи/schema.yaml",
          commit: "0123456",
        }),
        block: undefined,
        stop,
      });
      expect(useGitStore.getState().syncStop[path]).toEqual(stop);
      expect(path in useGitStore.getState().syncError).toBe(false);

      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      const control = dom.document.querySelector<HTMLButtonElement>(
        "[data-repository-control]",
      )!;
      // The preflight read on mount finds nothing and keeps the stop.
      expect(useGitStore.getState().syncStop[path]).toEqual(stop);
      expect(
        control
          .getAttribute("aria-label")
          ?.includes(m.git_sync_stop_publication_title()),
      ).toBe(true);
      expect(
        !!control.querySelector("[data-git-sync-stopped]") &&
          !control.querySelector("[data-git-sync-error]"),
      ).toBe(true);
      await act(async () => {
        control.click();
      });
      await settle();
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      const slot = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=publication]",
      )!;
      expect(dialog.querySelectorAll("[role=alert]").length).toBe(1);
      for (const text of [
        m.git_sync_stop_publication_title(),
        m.git_sync_stop_publication_markers(),
        m.git_sync_stop_publication_hint(),
      ])
        expect(slot.textContent?.includes(text)).toBe(true);
      const file = slot.querySelector<HTMLElement>(
        "[data-publication-stop-path]",
      )!;
      expect(file.textContent).toBe("Задачи/schema.yaml");
      expect(file.title).toBe("Задачи/schema.yaml");
      const shown = slot.querySelector<HTMLElement>(
        "[data-publication-stop-commit]",
      )!;
      expect(shown.textContent).toBe("0123456");
      expect(shown.title).toBe(commit);
      // No action of its own; Sync publishes once the file is fixed.
      expect(slot.querySelector("button")).toBe(null);
      expect(
        Array.from(dialog.querySelectorAll("button")).some(
          (button) => button.textContent === m.git_sync_action(),
        ),
      ).toBe(true);

      // Any other failure ends the stop and is an error again.
      syncFailure = "network down";
      expect((await syncSpace(path)).type).toBe("Failed");
      expect(path in useGitStore.getState().syncStop).toBe(false);
      expect(useGitStore.getState().syncError[path]).toBe("network down");

      // A background sync refused by the guard, then a published one.
      recordGitOperationOutcome({
        repository: path,
        active: false,
        report: null,
        error: { ...guard, finding: "unreadable" },
      });
      expect(useGitStore.getState().syncStop[path]).toEqual({
        ...stop,
        finding: "unreadable",
      });
      expect(path in useGitStore.getState().syncError).toBe(false);
      recordGitOperationOutcome({
        repository: path,
        active: false,
        report: { type: "success", publishedHead: commit },
        error: null,
      });
      expect(path in useGitStore.getState().syncStop).toBe(false);
    } finally {
      syncFailure = null;
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });
  test("an inseparable author period stays stopped with explicit review guidance", async () => {
    const dom = await createTestDom();
    mockGit(() => ({
      repository: path,
      state: "stopped",
      error: { kind: "git_version_author_conflict" },
    }));
    preflight = null;
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { recordAutoVersionOutcome } =
      await import("../api/git-auto-version-actions");
    const m = await import("@/paraglide/messages.js");
    try {
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      const control = dom.document.querySelector<HTMLButtonElement>(
        "[data-repository-control]",
      )!;
      expect(!!control.querySelector("[data-git-sync-stopped]")).toBe(true);
      await act(async () => control.click());
      await settle();
      const slot = dom.document.querySelector<HTMLElement>(
        "[data-git-sync-stop=commit]",
      )!;
      expect(slot.textContent).toContain(
        m.git_version_author_conflict_recovery(),
      );
      expect(useGitStore.getState().autoVersion[path]?.kind).toBe("commit");
      recordAutoVersionOutcome(project, { repository: path, error: null });
      expect(path in useGitStore.getState().autoVersion).toBe(false);
    } finally {
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  for (const locale of ["ru", "en"] as const) {
    test(`a refused automatic commit survives commit sync until this repository creates a version (${locale})`, () =>
      checkRefusedCommit(locale));
    test(`the Git dialog distinguishes a missed outcome from an unrecognized refusal (${locale})`, () =>
      checkRecoveredCommit(locale));
  }

  const refusal = {
    kind: "git_save_failed",
    repository: "Project",
    stage: "commit",
    cause: "hook",
    reason: "command_failed",
    exitCode: 1,
    pathCount: 1,
    pathSample: "Diary.md",
  };
  const refused = { repository: path, state: "stopped", error: refusal };
  const cleared = { repository: path, state: "cleared" };
  const unknown = { repository: path, state: "unknown" };
  const refresh = () =>
    emitNativeTestEvent("runtime:refresh", {
      projectPath: space.activeRootPath,
      spaces: [path],
    });
  const notify = (error: unknown) =>
    emitNativeTestEvent("git:auto-version", {
      projectPath: space.activeRootPath,
      repository: path,
      error,
    });

  async function checkRecoveredCommit(locale: "ru" | "en") {
    const dom = await createTestDom();
    preflight = null;
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const m = await import("@/paraglide/messages.js");
    const previous = getLocale();
    let response: unknown = unknown;
    let reads = 0;
    mockGit(() => {
      reads++;
      if (response instanceof Error) throw response;
      return response;
    }, false);
    const control = () =>
      dom.document.querySelector<HTMLButtonElement>(
        "[data-repository-control]",
      );
    const slot = () =>
      dom.document.querySelector("[data-git-sync-stop=commit]");
    try {
      await setLocale(locale, { reload: false });
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} />
        </TooltipProvider>,
      );
      await settle();
      expect(reads).toBe(1);
      expect(control()).toBeNull();
      response = new Error("offline");
      await act(refresh);
      expect(control()).toBeNull();
      response = refused;
      await act(refresh);
      expect(control()?.getAttribute("aria-label")).toContain(
        m.git_sync_stop_commit_title(),
      );
      await act(async () => control()!.click());
      await settle();
      expect(slot()?.textContent).toContain(refusal.pathSample);
      response = unknown;
      await act(refresh);
      expect(slot()?.textContent).toContain(m.git_sync_stop_commit_unknown());
      expect(slot()?.textContent).not.toContain(refusal.pathSample);
      expect(slot()?.querySelector("[data-commit-stop-cause]")).toBeNull();
      response = { ...refused, error: { kind: "general" } };
      await act(refresh);
      expect(slot()?.textContent).toContain(m.git_save_cause_unknown());
      expect(slot()?.textContent).not.toContain(
        m.git_sync_stop_commit_unknown(),
      );
      response = new Error("offline");
      const before = reads;
      await act(refresh);
      await settle();
      expect(reads).toBe(before + 1);
      expect(slot()?.textContent).toContain(m.git_sync_stop_commit_unknown());
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      await act(async () => {
        dialog.dispatchEvent(
          new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }),
        );
      });
      await settle();
      response = refused;
      await act(async () => control()!.click());
      await settle();
      expect(reads).toBe(before + 2);
      expect(slot()?.textContent).toContain(refusal.pathSample);
      response = null;
      await act(refresh);
      expect(slot()?.textContent).toContain(m.git_sync_stop_commit_unknown());
      await act(() => notify(refusal));
      expect(slot()?.textContent).toContain(refusal.pathSample);
      await act(() => notify(null));
      expect(slot()).toBeNull();
    } finally {
      await dom.render(null);
      useGitStore.getState().clear(path);
      await setLocale(previous, { reload: false });
      clearNativeMocks();
      await dom.dispose();
    }
  }

  test("an independent Space becoming inline cannot leave its refusal on the project", async () => {
    const dom = await createTestDom();
    const { useGitStore } = await import("../model/git-store");
    const { observeAutoVersions, recordAutoVersionOutcome } =
      await import("../api/git-auto-version-actions");
    const root = space.activeRootPath;
    const prior = Promise.withResolvers<unknown>();
    mockGit((repository) =>
      repository === path
        ? prior.promise
        : { repository: root, state: "unknown" },
    );
    const status = (repository: string) =>
      useGitStore.getState().applyStatus(path, {
        repository,
        branch: "main",
        ahead: 0,
        behind: 0,
        hasStaged: false,
        hasUnstaged: true,
        hasConflicts: false,
        tracking: null,
        files: [],
        totalFiles: 0,
        omittedFiles: 0,
      });
    status(path);
    recordAutoVersionOutcome(project, { repository: path, error: refusal });
    const subscription = observeAutoVersions(root, project);
    try {
      subscription.select(path);
      await settle();
      expect(useGitStore.getState().autoVersion[path]?.cause?.pathSample).toBe(
        "Diary.md",
      );
      status(root);
      subscription.select(root);
      await settle();
      prior.resolve(refused);
      await settle();
      expect(useGitStore.getState().autoVersion[path]).toBeUndefined();
      expect(useGitStore.getState().autoVersion[root]).toBeUndefined();
    } finally {
      subscription.dispose();
      await settle();
      useGitStore.getState().clear(path);
      useGitStore.getState().clear(root);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("a refresh before interest rejection grants exactly one more subscription attempt", async () => {
    const dom = await createTestDom();
    const { useGitStore } = await import("../model/git-store");
    const { observeAutoVersions } =
      await import("../api/git-auto-version-actions");
    const projectPath = space.activeRootPath;
    let publish: ((event: unknown) => void) | undefined;
    let attempts = 0;
    let reads = 0;
    const outdated = Promise.withResolvers<void>();
    const next = Promise.withResolvers<void>();
    mockNativeIpc(
      async (_, args) => {
        const { request, channel } = args as {
          request: { type: string; enabled?: boolean; operation?: string };
          channel?: { onmessage(event: unknown): void };
        };
        if (request.type === "connect_signals") {
          publish = channel?.onmessage;
          return 1;
        }
        if (request.type === "set_signal_interest") {
          if (!request.enabled) return null;
          attempts++;
          if (attempts === 1) return outdated.promise;
          if (attempts === 2) return next.promise;
          return null;
        }
        if (request.operation !== "git_auto_version")
          throw new Error(request.type);
        reads++;
        return refused;
      },
      { rawRuntimeRequests: true },
    );
    const subscription = observeAutoVersions(projectPath, project);
    try {
      subscription.select(path);
      await settle();
      expect(attempts).toBe(1);
      for (let i = 0; i < 2; i++)
        publish?.({
          name: "runtime:refresh",
          payload: { projectPath, spaces: [path] },
        });
      outdated.reject(new Error("superseded"));
      await settle();
      expect(attempts).toBe(2);
      expect(reads).toBe(0);
      next.resolve();
      await settle();
      expect(attempts).toBe(2);
      expect(reads).toBe(1);
      expect(useGitStore.getState().autoVersion[path]?.cause?.pathSample).toBe(
        "Diary.md",
      );
    } finally {
      subscription.dispose();
      await settle();
      useGitStore.getState().clear(path);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("Git waits for project interest and hydration and preserves live legacy signals until a gap", async () => {
    const dom = await createTestDom();
    const { useGitStore } = await import("../model/git-store");
    const { observeAutoVersions, recordAutoVersionOutcome } =
      await import("../api/git-auto-version-actions");
    const projectPath = space.activeRootPath;
    let publish: ((event: unknown) => void) | undefined;
    let attempts = 0;
    let reads = 0;
    const confirmed = Promise.withResolvers<void>();
    let response: unknown = refused;
    mockNativeIpc(
      async (_, args) => {
        const { request, channel } = args as {
          request: { type: string; enabled?: boolean; operation?: string };
          channel?: { onmessage(event: unknown): void };
        };
        if (request.type === "connect_signals") {
          publish = channel?.onmessage;
          return 1;
        }
        if (request.type === "set_signal_interest") {
          if (!request.enabled) return null;
          if (++attempts === 1) throw new Error("owner unavailable");
          return confirmed.promise;
        }
        if (request.operation !== "git_auto_version")
          throw new Error(request.type);
        reads++;
        return response;
      },
      { rawRuntimeRequests: true },
    );
    const hydrate = () =>
      publish?.({
        name: "runtime:refresh",
        payload: { projectPath, spaces: [path] },
      });
    const connection = (phase: string) =>
      publish?.({
        name: "runtime:connection",
        payload: { projectPath, status: { phase } },
      });
    const live = (error: unknown) =>
      publish?.({
        name: "git:auto-version",
        payload: { projectPath, repository: path, error },
      });
    const warning = () => useGitStore.getState().autoVersion[path];
    recordAutoVersionOutcome(project, { repository: path, error: refusal });
    const subscription = observeAutoVersions(projectPath, project);
    try {
      subscription.select(path);
      await settle();
      expect(attempts).toBe(1);
      expect(warning()?.unknown).toBe(true);
      hydrate();
      await settle();
      expect(attempts).toBe(2);
      expect(reads).toBe(0);
      confirmed.resolve();
      await settle();
      expect(reads).toBe(1);
      expect(warning()?.cause?.pathSample).toBe("Diary.md");
      connection("disconnected");
      subscription.select(path);
      subscription.retry();
      live(null);
      connection("connected");
      await settle();
      expect(warning()?.unknown).toBe(true);
      expect(reads).toBe(1);
      response = null;
      hydrate();
      await settle();
      expect(reads).toBe(2);
      expect(warning()?.unknown).toBe(true);
      live(refusal);
      await settle();
      subscription.select("/project/other");
      subscription.select(path);
      await settle();
      expect(warning()?.cause?.pathSample).toBe("Diary.md");
      hydrate();
      await settle();
      expect(warning()?.unknown).toBe(true);
      live(null);
      await settle();
      expect(warning()).toBeUndefined();
    } finally {
      subscription.dispose();
      await settle();
      useGitStore.getState().clear(path);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("Git invalidations coalesce in flight and supersede old generations of the same path", async () => {
    const dom = await createTestDom();
    const { useGitStore } = await import("../model/git-store");
    const { observeAutoVersions, recordAutoVersionOutcome } =
      await import("../api/git-auto-version-actions");
    const first = Promise.withResolvers<unknown>();
    let answer: unknown = first.promise;
    const other = "/project/other";
    const reads: string[] = [];
    mockGit((repository) => {
      reads.push(repository);
      return repository === other ? { ...cleared, repository } : answer;
    });
    const current = () => useGitStore.getState().autoVersion;
    recordAutoVersionOutcome(project, { repository: other, error: refusal });
    let subscription = observeAutoVersions(space.activeRootPath, project);
    try {
      subscription.select(path);
      expect(reads).toEqual([]);
      await settle();
      expect(reads).toEqual([path, other]);
      expect(current()[other]).toBeUndefined();
      answer = refused;
      await notify(null);
      await notify(null);
      expect(reads.length).toBe(2);
      first.resolve(cleared);
      await settle();
      expect(reads.length).toBe(3);
      expect(current()[path]?.cause?.pathSample).toBe("Diary.md");
      // The late signal is an invalidation, even when it carries success.
      await notify(null);
      await settle();
      expect(reads.length).toBe(4);
      expect(current()[path]?.cause?.pathSample).toBe("Diary.md");
      const stale = Promise.withResolvers<unknown>();
      answer = stale.promise;
      await notify(null);
      await settle();
      answer = cleared;
      await refresh();
      await settle();
      stale.resolve(refused);
      await settle();
      expect(current()[path]).toBeUndefined();
      const disconnected = Promise.withResolvers<unknown>();
      answer = disconnected.promise;
      await refresh();
      await settle();
      subscription.dispose();
      subscription = observeAutoVersions("/second", "second");
      subscription.select("/second");
      answer = { repository: "/second", state: "unknown" };
      await settle();
      subscription.dispose();
      answer = refused;
      subscription = observeAutoVersions(space.activeRootPath, project);
      subscription.select(path);
      await settle();
      disconnected.reject(new Error("late rejection"));
      await settle();
      expect(current()[path]?.cause?.pathSample).toBe("Diary.md");
      subscription.select(other);
      await settle();
      expect(reads.at(-1)).toBe(other);
      expect(current()[path]?.cause?.pathSample).toBe("Diary.md");
      answer = cleared;
      await refresh();
      await settle();
      expect(current()[path]).toBeUndefined();
    } finally {
      subscription.dispose();
      await settle();
      useGitStore.getState().clear(path);
      useGitStore.getState().clear(other);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  test("publication and conflict take priority while each outcome can clear independently", async () => {
    const dom = await createTestDom();
    preflight = null;
    let response: unknown = cleared;
    mockGit(() => response, false);
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { gitSyncStopTitle } = await import("./git-sync-stop-copy");
    const m = await import("@/paraglide/messages.js");
    const label = () =>
      dom.document
        .querySelector("[data-repository-control]")
        ?.getAttribute("aria-label");
    try {
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} />
        </TooltipProvider>,
      );
      await settle();
      await act(async () =>
        useGitStore.getState().setPublication(path, {
          childHead: "head",
          child: "published",
          parent: { repository: "/project", pointer: "local", target: "t" },
        }),
      );
      response = refused;
      await act(refresh);
      expect(label()).not.toContain(m.git_sync_stop_commit_title());
      await act(async () => useGitStore.getState().setPublication(path, null));
      expect(label()).toContain(m.git_sync_stop_commit_title());
      for (const stop of [
        {
          kind: "conflict" as const,
          files: ["Diary.md"],
          kinds: [],
          service: [],
        },
        {
          kind: "publication" as const,
          path: "Diary.md",
          commit: "abc",
          finding: "conflict_markers" as const,
        },
      ]) {
        await act(async () => useGitStore.getState().setSyncStop(path, stop));
        response = refused;
        await act(refresh);
        expect(label()).toContain(gitSyncStopTitle(stop));
        await act(async () => useGitStore.getState().setSyncStop(path, null));
        expect(label()).toContain(m.git_sync_stop_commit_title());
        await act(async () => useGitStore.getState().setSyncStop(path, stop));
        response = cleared;
        await act(refresh);
        expect(label()).toContain(gitSyncStopTitle(stop));
        await act(async () => useGitStore.getState().setSyncStop(path, null));
        expect(label()).toBeUndefined();
      }
    } finally {
      await dom.render(null);
      useGitStore.getState().clear(path);
      clearNativeMocks();
      await dom.dispose();
    }
  });

  async function checkRefusedCommit(locale: "ru" | "en") {
    const dom = await createTestDom();
    preflight = null;
    const refusal = {
      kind: "git_save_failed",
      repository: "Исследования",
      stage: "commit",
      cause: "hook",
      reason: "command_failed",
      exitCode: 1,
      pathCount: 1,
      pathSample: "Page.md",
    };
    mockGit(() => ({ repository: path, state: "stopped", error: refusal }));
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { syncSpace } = await import("../api/git-actions");
    const { recordAutoVersionOutcome } =
      await import("../api/git-auto-version-actions");
    const m = await import("@/paraglide/messages.js");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const { relativeTime } = await import("@/shared/lib/relative-time");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    const previousLocale = getLocale();
    try {
      await setLocale(locale, { reload: false });

      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      const control = dom.document.querySelector<HTMLButtonElement>(
        "[data-repository-control]",
      )!;
      // The preflight read on mount finds nothing and keeps the stop.
      expect(useGitStore.getState().autoVersion[path]?.kind).toBe("commit");
      expect(
        control
          .getAttribute("aria-label")
          ?.includes(m.git_sync_stop_commit_title()),
      ).toBe(true);
      expect(!!control.querySelector("[data-git-sync-stopped]")).toBe(true);
      await act(async () => {
        control.click();
      });
      await settle();
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      const slot = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=commit]",
      )!;
      for (const text of [
        m.git_sync_stop_commit_title(),
        m.git_failure_cause_hook(),
        m.git_save_cause_count({ count: "1" }),
        refusal.pathSample,
        m.git_sync_stop_commit_hint(),
      ])
        expect(slot.textContent?.includes(text)).toBe(true);
      expect(slot.querySelector("button")).toBe(null);
      const timestamp = () =>
        dialog.querySelector("[data-git-last-synced]")?.textContent;
      expect(timestamp()).toBe(
        m.git_sync_dialog_commits_no_date({ branch: "main" }),
      );
      // Sync still runs and does not end the stop: only the next automatic
      // version does.
      expect(
        Array.from(dialog.querySelectorAll("button")).some(
          (button) => button.textContent === m.git_sync_action(),
        ),
      ).toBe(true);
      syncReport = { type: "success", publishedHead: "abc" };
      const syncedAt = Date.now() - 5 * 60_000;
      const ago = relativeTime(new Date(syncedAt).toISOString(), locale);
      await act(async () => {
        expect((await syncSpace(path)).type).toBe("Success");
        recordGitOperationOutcome({
          repository: path,
          active: false,
          report: { type: "success", publishedHead: "abc" },
          error: null,
          syncedAt,
        });
        recordAutoVersionOutcome(project, {
          repository: "/project/other",
          error: null,
        });
      });
      expect(timestamp()).toBe(
        m.git_sync_dialog_commits_synced({ branch: "main", ago }),
      );
      expect(dialog.textContent).toContain(m.git_failure_cause_hook());
      expect(dialog.textContent).toContain(m.git_sync_stop_commit_hint());

      await act(async () => {
        recordAutoVersionOutcome(project, {
          repository: path,
          error: { ...refusal, cause: "raw stderr" },
        });
      });
      expect(dialog.textContent).toContain(m.git_save_cause_unknown());
      expect(dialog.textContent).toContain(refusal.pathSample);
      expect(dialog.textContent).not.toContain("raw stderr");

      await act(async () => {
        recordAutoVersionOutcome(project, { repository: path, error: null });
      });
      expect(dialog.querySelector("[data-git-sync-stop=commit]")).toBe(null);
      expect(timestamp()).toBe(
        m.git_sync_dialog_synced({ branch: "main", ago }),
      );
      expect(path in useGitStore.getState().syncStop).toBe(false);
      await dom.render(null);
      // An outcome without a stop leaves other stops alone.
      useGitStore.getState().setSyncStop(path, {
        kind: "conflict",
        files: ["Page.md"],
        kinds: [],
        service: [],
      });
      recordAutoVersionOutcome(project, { repository: path, error: null });
      expect(useGitStore.getState().syncStop[path]?.kind).toBe("conflict");
    } finally {
      await dom.render(null);
      useGitStore.getState().clear(path);
      await setLocale(previousLocale, { reload: false });
      clearNativeMocks();
      await dom.dispose();
    }
  }

  test("a background conflict stops with its files and kinds until the next preflight", async () => {
    const dom = await createTestDom();
    mockGit();
    preflight = null;
    const { useGitStore } = await import("../model/git-store");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    const m = await import("@/paraglide/messages.js");
    const incoming = {
      repository: path,
      active: false,
      report: {
        type: "incomingConflict",
        files: [
          { path: "Page.md", kind: "page_properties" },
          // An item of a Collection the sidebar has not loaded.
          {
            path: "Задачи/Вторая.md",
            kind: "page_properties",
            name: "Вторая",
          },
          { path: "space", kind: "space_pointer" },
        ],
        service: [{ path: "space", state: "space_diverged" }],
      } satisfies SyncResultDto,
      error: null,
    };
    try {
      recordGitOperationOutcome(incoming);
      expect(useGitStore.getState().syncStop[path]).toEqual({
        kind: "incoming",
        files: [
          { path: "Page.md", kind: "page_properties" },
          {
            path: "Задачи/Вторая.md",
            kind: "page_properties",
            name: "Вторая",
          },
          { path: "space", kind: "space_pointer" },
        ],
        service: [{ path: "space", state: "space_diverged" }],
      });

      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} onOpenPage={() => {}} />
        </TooltipProvider>,
      );
      await settle();
      const control = dom.document.querySelector<HTMLButtonElement>(
        "[data-repository-control]",
      )!;
      // The preflight read of the repository on mount does not end it.
      expect(useGitStore.getState().syncStop[path]?.kind).toBe("incoming");
      expect(
        control
          .getAttribute("aria-label")
          ?.includes(m.git_sync_stop_incoming_title()),
      ).toBe(true);
      // The existing «sync stopped» state, not an error.
      expect(!!control.querySelector("[data-git-sync-stopped]")).toBe(true);
      expect(control.querySelector("[data-git-sync-error]")).toBe(null);
      await act(async () => {
        control.click();
      });
      await settle();
      const dialog = dom.document.querySelector<HTMLElement>("[role=dialog]")!;
      const slot = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=incoming]",
      )!;
      expect(slot.textContent?.includes(m.git_sync_stop_incoming_title())).toBe(
        true,
      );
      expect(
        slot.textContent?.includes(m.git_sync_stop_incoming_description()),
      ).toBe(true);
      const rows = Array.from(
        slot.querySelectorAll<HTMLElement>("[data-git-incoming-conflict]"),
      );
      expect(rows.map((row) => row.dataset.gitIncomingConflict)).toEqual([
        "page_properties",
        "page_properties",
        "space_pointer",
      ]);
      // Rows are named as at a merge stop, the full path in their hint.
      expect(rows[0].textContent).toBe(
        `Page.md${m.git_conflict_kind_page_properties()}`,
      );
      expect(rows[1].textContent).toBe(
        `Вторая${m.git_conflict_kind_page_properties()}`,
      );
      expect(
        Array.from(rows, (row) =>
          row.querySelector("[title]")?.getAttribute("title"),
        ),
      ).toEqual(["Page.md", "Задачи/Вторая.md", "space"]);
      expect(rows[2].textContent).toBe(
        `space${m.git_conflict_kind_space_pointer()} · ${m.git_sync_service_space_diverged()}`,
      );
      expect(slot.querySelector("button")).toBe(null);
      const buttons = Array.from(dialog.querySelectorAll("button"));
      expect(
        buttons.some(
          (button) => button.textContent === m.git_sync_abort_action(),
        ),
      ).toBe(false);
      const resolve = buttons.find(
        (button) => button.textContent === m.git_sync_stop_incoming_action(),
      )!;
      expect(!!resolve).toBe(true);

      // «Синхронизировать и разрешить» runs an explicit sync, which enters
      // the merge state.
      syncArgs.length = 0;
      syncReport = { type: "conflict", files: ["Page.md"] };
      await act(async () => {
        resolve.click();
      });
      await settle();
      expect(syncArgs.length).toBe(1);
      expect((syncArgs[0] as { background?: boolean }).background).toBe(false);
      expect(useGitStore.getState().syncStop[path]?.kind).toBe("conflict");

      // The next background preflight without a conflict ends the stop.
      await act(async () => {
        useGitStore.getState().setSyncStop(path, null);
        recordGitOperationOutcome(incoming);
      });
      expect(useGitStore.getState().syncStop[path]?.kind).toBe("incoming");
      await act(async () => {
        recordGitOperationOutcome({
          repository: path,
          active: false,
          report: { type: "success", publishedHead: "abc" },
          error: null,
        });
      });
      expect(path in useGitStore.getState().syncStop).toBe(false);

      // On a Git without merges in memory, diverged commits wait for Sync.
      await act(async () => {
        recordGitOperationOutcome({
          repository: path,
          active: false,
          report: { type: "explicitSyncRequired" },
          error: null,
        });
      });
      await settle();
      const explicit = dialog.querySelector<HTMLElement>(
        "[data-git-sync-stop=explicit_sync]",
      )!;
      expect(
        explicit.textContent?.includes(m.git_sync_stop_explicit_title()),
      ).toBe(true);
      expect(
        explicit.textContent?.includes(m.git_sync_stop_explicit_description()),
      ).toBe(true);
      expect(
        Array.from(dialog.querySelectorAll("button")).some(
          (button) => button.textContent === m.git_sync_action(),
        ),
      ).toBe(true);
    } finally {
      useGitStore.getState().clear(path);
      await dom.render(null);
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
