import assert from "node:assert/strict";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import type { GitStatus } from "@/features/git";
import {
  clearNativeMocks,
  emitNativeTestEvent,
  mockNativeIpc,
} from "@/platform/native/testing";

if (process.env.SVODE_CHANGES_DOM !== "1") {
  test("Changes DOM scenarios", () => {
    const child = spawnSync(
      process.execPath,
      ["test", "--timeout", "20000", fileURLToPath(import.meta.url)],
      { env: { ...process.env, SVODE_CHANGES_DOM: "1" }, encoding: "utf8" },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 60_000);
} else {
  for (const locale of ["en", "ru"] as const) {
    test(`file and parent markers follow only their own Space and preserve pending edits (${locale})`, async () => {
      const f = await reconciliationFixture(locale);
      const { project, neighbor, m, doc, answers, trigger } = f;
      const marker = (id: string) =>
        doc.querySelector<HTMLElement>(`[data-marker="${id}"] [aria-label]`);
      const loading = Promise.withResolvers<GitStatus>();
      try {
        answers.set(project, staged("folder/Diary.md"));
        answers.set(neighbor, staged());
        await f.mount("main", true);
        expect(trigger().textContent).toBe("1");
        expect(marker("file")?.getAttribute("aria-label")).toContain(
          m.git_status_changed(),
        );
        expect(marker("folder")?.getAttribute("aria-label")).toContain(
          m.git_status_has_changes_inside(),
        );
        expect(marker("root")?.getAttribute("aria-label")).toContain(
          m.git_status_has_changes_inside(),
        );
        expect(marker("neighbor")).toBeNull();
        const editor = marker("editor")!.getAttribute("aria-label");
        answers.set(project, loading.promise);
        await f.refresh();
        for (const id of ["file", "folder", "root"]) {
          expect(marker(id)?.getAttribute("aria-label")).toContain(
            m.git_status_last_known(),
          );
        }
        await f.step(() => {
          marker("file")!.tabIndex = -1;
          marker("file")!.focus();
        });
        expect(doc.querySelector('[role="tooltip"]')?.textContent).toContain(
          m.git_status_last_known(),
        );
        await f.step(() => loading.reject(timeout));
        expect(marker("folder")?.getAttribute("aria-label")).toContain(
          m.git_status_last_known(),
        );
        expect(marker("editor")?.getAttribute("aria-label")).toBe(editor);
        answers.set(project, staged());
        await f.refresh();
        expect(marker("file")).toBeNull();
        expect(marker("folder")).toBeNull();
        expect(marker("root")).toBeNull();
        expect(marker("editor")?.getAttribute("aria-label")).toBe(editor);
        expect(trigger().textContent).toBe("");
        await f.step(() => trigger().click());
        expect(f.body().textContent).toContain(m.changes_clean());
        answers.set(project, staged("folder/Diary.md"));
        await f.refresh();
        expect(f.row("folder/Diary.md")).toBeTruthy();
        expect(f.row("draft.md")).toBeNull();
        expect(trigger().textContent).toBe("1");
        expect(marker("file")?.getAttribute("aria-label")).not.toContain(
          m.git_status_last_known(),
        );
        expect(marker("neighbor")).toBeNull();
      } finally {
        loading.resolve(staged());
        await f.dispose();
      }
    });

    test(`session checks empty Spaces and retains the filtered row across sections (${locale})`, async () => {
      const f = await reconciliationFixture(locale);
      const { project, neighbor, m, trigger, body, row, doc, answers, reads } =
        f;
      const unavailable = () => {
        expect(trigger().textContent).toBe("");
        expect(trigger().getAttribute("aria-label")).toBe(
          m.changes_session_title(),
        );
        expect(body().textContent).toContain(
          m.changes_repository_timeout({ repository: timeout.repository }),
        );
        f.assertNoEmptyClaim();
      };
      const failed = Promise.withResolvers<GitStatus>();
      try {
        answers.set(project, staged());
        answers.set(neighbor, failed.promise);
        await f.mount("session");
        await f.step(() => trigger().click());
        f.assertNoEmptyClaim();
        await f.step(() => failed.reject(timeout));
        unavailable();
        answers.set(project, staged("Diary.md"));
        await f.refresh();
        unavailable();
        expect(row("Diary.md")).toBeTruthy();
        await f.assertBlocked();
        await selectChangeFilter(f.dom, m.changes_filter_modified());
        await f.step(() => {
          row("Diary.md").focus();
          row("Diary.md").click();
        });
        const surviving = row("Diary.md");
        const assertSurvived = () => {
          expect(surviving.isConnected).toBe(true);
          expect(doc.activeElement === surviving).toBe(true);
          expect(surviving.getAttribute("aria-expanded")).toBe("true");
          expect(f.filter()).toContain(m.changes_filter_modified());
        };
        answers.set(neighbor, staged("Other.md", "Diary.md"));
        reads.length = 0;
        await f.retry();
        expect(reads).toEqual([neighbor]);
        expect(trigger().textContent).toBe("3");
        expect(f.commit().disabled).toBe(false);
        expect(f.agent().disabled).toBe(false);
        expect(row("Other.md")).toBeTruthy();
        const diaries = doc.querySelectorAll(
          '[data-changes-item-trigger="Diary.md"]',
        );
        expect(diaries.length).toBe(2);
        expect(diaries[1].getAttribute("aria-expanded")).toBe("false");
        assertSurvived();
        answers.set(neighbor, staged());
        await f.refresh([neighbor]);
        expect(trigger().textContent).toBe("1");
        assertSurvived();

        const delayed = Promise.withResolvers<GitStatus>();
        answers.set(neighbor, delayed.promise);
        await f.refresh([neighbor], true);
        expect(body().textContent).toContain(m.changes_updating());
        await f.assertBlocked();
        await f.step(() => delayed.reject(timeout));
        unavailable();
        assertSurvived();
        answers.set(neighbor, {
          ...staged("Other.md"),
          omittedFiles: 1,
          totalFiles: 2,
        });
        await f.refresh([neighbor]);
        expect(trigger().textContent).toBe("2+");
        expect(
          body().querySelector("[data-changes-list-truncated]"),
        ).toBeTruthy();
        assertSurvived();
        answers.set(project, staged());
        await f.refresh();
        expect(doc.activeElement === row("Other.md")).toBe(true);
        answers.set(neighbor, staged());
        await f.refresh([neighbor]);
        expect(doc.activeElement === body()).toBe(true);
        expect(trigger().getAttribute("aria-label")).toBe(
          m.changes_session_clean_label(),
        );
        expect(body().textContent).toContain(m.changes_clean());
        answers.set(project, staged("Diary.md"));
        answers.set(neighbor, staged("Other.md"));
        await f.refresh([neighbor]);
        await selectChangeFilter(f.dom, m.changes_filter_deleted());
        expect(body().textContent).toContain(m.changes_filter_empty());
        expect(body().querySelector("section:not([hidden])")).toBeNull();
      } finally {
        failed.resolve(staged());
        await f.dispose();
      }
    });

    for (const origin of ["main", "peek"] as const) {
      test(`${origin} reconciles staged and clean files in place (${locale})`, async () => {
        const f = await reconciliationFixture(locale);
        const { m, project, doc, trigger, body, row, answers } = f;
        const title = m.changes_scope_title({ name: "README" });
        const pending = Promise.withResolvers<GitStatus>();
        try {
          answers.set(project, staged("Diary.md"));
          await f.mount(origin);
          expect(trigger().textContent).toBe("1");
          answers.set(project, pending.promise);
          await f.refresh();
          expect(trigger().textContent).toBe("");
          expect(trigger().getAttribute("aria-label")).toBe(title);
          await f.step(() => trigger().focus());
          expect(doc.querySelector('[role="tooltip"]')?.textContent).toBe(
            title,
          );
          await f.step(() => trigger().click());
          expect(body().textContent).toContain(m.changes_updating());
          expect(body().textContent).toContain(m.git_status_last_known());
          expect(row("Diary.md").getAttribute("aria-label")).toContain(
            m.changes_modified(),
          );
          await f.assertBlocked();
          await f.step(() => pending.reject(new Error("offline")));
          expect(body().textContent).toContain(m.changes_repository_failed());
          expect(body().textContent).toContain(m.git_status_last_known());
          expect(row("Diary.md")).toBeTruthy();
          await f.assertBlocked();

          answers.set(project, staged("Diary.md", "notes.md", "removed.md"));
          await f.retry();
          expect(trigger().textContent).toBe("3");
          expect(body().textContent).not.toContain(m.git_status_last_known());
          const { useGitStore } = await import("@/features/git");
          // A command can replace the snapshot before another render.
          await f.step(() => {
            row("removed.md").focus();
            useGitStore
              .getState()
              .applyStatus(project, staged("Diary.md", "notes.md"));
          });
          expect(
            doc.activeElement?.getAttribute("data-changes-item-trigger"),
          ).toBe("notes.md");
          await selectChangeFilter(f.dom, m.changes_filter_modified());
          await f.step(() => {
            row("Diary.md").focus();
            row("Diary.md").click();
          });
          expect(body().textContent).toContain(m.changes_index_only());
          answers.set(project, staged("Diary.md"));
          await f.refresh();
          expect(doc.activeElement === row("Diary.md")).toBe(true);
          expect(row("Diary.md").getAttribute("aria-expanded")).toBe("true");
          expect(f.filter()).toBe(`${m.changes_filter_modified()} · 1`);

          answers.set(project, staged());
          await f.refresh();
          expect(row("Diary.md")).toBeNull();
          expect(doc.activeElement === body()).toBe(true);
          expect(body().textContent).toContain(m.changes_clean());
          expect(trigger().getAttribute("aria-label")).toBe(
            m.changes_scope_clean_label({ name: "README" }),
          );
          const loading = Promise.withResolvers<GitStatus>();
          answers.set(project, loading.promise);
          await f.refresh();
          expect(trigger().getAttribute("aria-label")).toBe(title);
          expect(body().textContent).toContain(m.changes_updating());
          f.assertNoEmptyClaim();
          await f.step(() => loading.reject(timeout));
          expect(body().textContent).toContain(
            m.changes_repository_timeout({ repository: timeout.repository }),
          );
          f.assertNoEmptyClaim();
          answers.set(project, staged("Diary.md"));
          await f.refresh();
          expect(trigger().textContent).toBe("1");
          expect(row("Diary.md")).toBeTruthy();
          expect(body().querySelector('[role="alert"]')).toBeNull();

          await selectChangeFilter(f.dom, m.changes_filter_deleted());
          expect(body().textContent).toContain(m.changes_filter_empty());
          const filtered = Promise.withResolvers<GitStatus>();
          answers.set(project, filtered.promise);
          await f.refresh();
          expect(f.filter()).toBe(m.changes_filter_deleted());
          f.assertNoEmptyClaim();
          await f.step(() => filtered.reject(timeout));
          expect(f.filter()).toBe(m.changes_filter_deleted());
          f.assertNoEmptyClaim();
          answers.set(project, {
            ...staged("Diary.md"),
            omittedFiles: 2,
            totalFiles: 3,
          });
          await f.refresh();
          expect(trigger().textContent).toBe("1+");
          expect(f.filter()).toBe(`${m.changes_filter_deleted()} · 0+`);
          expect(
            body().querySelector("[data-changes-list-truncated]"),
          ).toBeTruthy();
          f.assertNoEmptyClaim();
          const filter = doc.querySelector<HTMLButtonElement>(
            '[data-changes-toolbar] [role="combobox"]',
          )!;
          await f.step(() => filter.focus());
          answers.set(project, staged());
          await f.refresh();
          expect(doc.activeElement === filter).toBe(true);
        } finally {
          pending.resolve(staged());
          await f.dispose();
        }
      });
    }

    test(`standalone window recovers without a snapshot and preserves a pending save (${locale})`, async () => {
      const f = await reconciliationFixture(locale);
      const { project, m, body, answers, commands } = f;
      const { useGitStore } = await import("@/features/git");
      const { registerPageSaveOwner } = await import("@/features/git/editor");
      const loading = Promise.withResolvers<GitStatus>();
      const saving = Promise.withResolvers<null>();
      const release = registerPageSaveOwner(project, "Diary.md", {
        save: () => {
          commands.push("save");
          return commands.length === 1 ? saving.promise : Promise.resolve(null);
        },
        saveAll: async () => {
          commands.push("saveAll");
          return null;
        },
        sourceConflict: () => null,
      });
      try {
        answers.set(project, loading.promise);
        await f.mount("window");
        f.assertNoEmptyClaim();
        expect(body().textContent).toContain(m.changes_updating());
        expect(body().textContent).not.toContain(m.git_status_last_known());
        expect(f.commit()).toBeNull();
        await f.step(() => loading.reject(new Error("offline")));
        expect(body().textContent).toContain(m.changes_repository_failed());
        expect(body().textContent).not.toContain(m.git_status_last_known());
        f.assertNoEmptyClaim();
        await f.step(() => f.shortcut(false));
        expect(commands).toEqual([]);
        answers.set(project, staged("Diary.md"));
        await f.retry();
        expect(body().textContent).toContain(m.changes_index_only());
        expect(f.commit().disabled).toBe(false);
        await f.step(() => f.commit().click());
        expect(commands).toEqual(["save"]);
        const state = useGitStore.getState;
        const warning = {
          kind: "commit" as const,
          cause: null,
          branchMessage: null,
          project,
        };
        await f.step(() => {
          state().setAutoVersion(project, warning);
          state().setSyncStop(project, { kind: "explicit_sync" });
          state().setPublicationBlock(project, {
            project,
            spaces: [{ path: "Neighbor", class: "local_commits" }],
          });
        });
        const held = Promise.withResolvers<GitStatus>();
        answers.set(project, held.promise);
        await f.refresh();
        await f.step(() => held.reject(timeout));
        await f.step(() =>
          saving.reject({
            kind: "repository_access_denied",
            repositoryId: project,
            status: "unknown",
            reason: "expired",
          }),
        );
        expect(f.doc.body.textContent).toContain(m.changes_save_failed());
        expect(f.commit().disabled).toBe(true);
        const resumeSave = () =>
          [
            ...f.doc.querySelectorAll<HTMLButtonElement>(
              '[data-slot="sheet-footer"] button',
            ),
          ].find(
            (button) =>
              button.textContent ===
              m.git_access_preflight_retry({ action: m.changes_save() }),
          );
        expect(resumeSave()?.disabled).toBe(true);
        await f.step(() => resumeSave()!.click());
        await f.step(() => f.shortcut(false));
        expect(commands).toEqual(["save"]);
        answers.set(project, staged("Diary.md"));
        await f.retry();
        expect(f.doc.body.textContent).toContain(m.changes_save_failed());
        expect(f.commit().disabled).toBe(false);
        expect(state().autoVersion[project]).toEqual(warning);
        expect(state().syncStop[project]?.kind).toBe("explicit_sync");
        expect(state().publicationBlock[project]?.spaces[0]?.path).toBe(
          "Neighbor",
        );
        expect(resumeSave()?.disabled).toBe(false);
        await f.step(() => resumeSave()!.click());
        expect(commands).toEqual(["save", "save"]);
        expect(f.doc.body.textContent).not.toContain(m.changes_save_failed());
      } finally {
        loading.resolve(staged());
        saving.resolve(null);
        release();
        await f.dispose();
      }
    });
  }

  test("a removed row on the second page keeps focus on its visible neighbor", async () => {
    const f = await reconciliationFixture("en");
    const { answers, project, doc, m, row } = f;
    const paths = Array.from(
      { length: 100 },
      (_, index) => `note-${index + 1}.md`,
    );
    try {
      answers.set(project, staged(...paths));
      await f.mount("main");
      await f.step(() => f.trigger().click());
      const more = [...f.body().querySelectorAll("button")].find(
        (node) => node.textContent === m.changes_more({ count: "50" }),
      )!;
      await f.step(() => more.click());
      await f.step(() => row("note-80.md").focus());
      answers.set(
        project,
        staged(...paths.filter((path) => path !== "note-80.md")),
      );
      await f.refresh();
      expect(row("note-81.md")).toBeTruthy();
      expect(doc.activeElement === row("note-81.md")).toBe(true);
    } finally {
      await f.dispose();
    }
  });

  test("inspection is passive and save shortcuts retain their origin", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const calls: string[] = [];
    let dirty = true;
    let accessStatus = "local";
    let failSave = true;
    const status = () => ({
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: dirty,
      hasConflicts: false,
      tracking: null,
      files: dirty ? [{ path: "contract/note.md", state: "modified" }] : [],
    });
    mockNativeIpc(
      (command, args) => {
        calls.push(command);
        if (command === "git_status") return status();
        if (command === "repository_access_get")
          return {
            status: accessStatus,
            repositoryId: "repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_working_tree_item")
          return {
            ...(args as object),
            state: "no_content_diff",
            before: "same",
            after: "same",
          };
        throw new Error(`Unexpected command: ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { Sheet, SheetContent, SheetTitle } =
      await import("@/components/ui/sheet");
    const { registerPageSaveOwner } = await import("@/features/git/editor");
    const { refreshGitStatus } = await import("@/features/git");
    let saved = 0;
    let savedAll = 0;
    let peekCloses = 0;
    const release = registerPageSaveOwner("/project", "contract/note.md", {
      save: async () => {
        saved++;
        if (failSave) throw new Error("Synthetic save failure");
        dirty = false;
        await refreshGitStatus("/project");
        return null;
      },
      saveAll: async () => {
        savedAll++;
        return null;
      },
      sourceConflict: () => null,
    });
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <Sheet
              open
              onOpenChange={(open) => {
                if (!open) peekCloses++;
              }}
            >
              <SheetContent aria-describedby={undefined}>
                <SheetTitle>Page Peek</SheetTitle>
                <div
                  id="origin-draft"
                  contentEditable
                  suppressContentEditableWarning
                >
                  preserved draft
                </div>
                <ChangesControl
                  origin="peek"
                  target={{
                    kind: "page",
                    sourceShape: "file",
                    spacePath: "/project",
                    path: "contract/note.md",
                    name: "Note",
                  }}
                />
              </SheetContent>
            </Sheet>
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      const trigger = dom.window.document.querySelector<HTMLButtonElement>(
        "[data-changes-trigger]",
      )!;
      expect(Boolean(trigger)).toBe(true);
      await act(async () => {
        trigger.click();
        await nextFrame(dom);
      });
      expect(calls.includes("git_working_tree_item")).toBe(true);
      expect(
        dom.window.document.querySelectorAll('[role="dialog"]').length,
      ).toBe(2);
      const { peek_close } = await import("@/paraglide/messages.js");
      const changesSheet =
        dom.window.document.querySelectorAll('[role="dialog"]')[1]!;
      // × of the Changes Sheet is the shared peek Close.
      expect(
        changesSheet.querySelector('[data-slot="sheet-close"]'),
      ).toBeNull();
      expect(
        Boolean(changesSheet.querySelector(`[aria-label="${peek_close()}"]`)),
      ).toBe(true);
      expect(calls.some((name) => /write|commit|verify/.test(name))).toBe(
        false,
      );
      expect(
        Boolean(dom.window.document.querySelector("[data-changes-body]")),
      ).toBe(true);
      await act(async () => {
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "s",
            ctrlKey: true,
            shiftKey: true,
            bubbles: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(savedAll).toBe(1);
      expect(saved).toBe(0);
      const save = dom.window.document.querySelector<HTMLButtonElement>(
        '[data-slot="sheet-footer"] button',
      )!;
      expect(save.disabled).toBe(false);
      await act(async () => {
        save.click();
        await nextFrame(dom);
      });
      expect(saved).toBe(1);
      expect(
        Boolean(
          dom.window.document.querySelector('[data-slot="sheet-footer"]'),
        ),
      ).toBe(true);
      accessStatus = "unknown";
      await act(async () => {
        dom.window.dispatchEvent(new dom.window.Event("focus"));
        await nextFrame(dom);
      });
      expect(
        dom.window.document.querySelector<HTMLButtonElement>(
          '[data-slot="sheet-footer"] button',
        )!.disabled,
      ).toBe(true);
      expect(
        Boolean(dom.window.document.querySelector("[data-changes-body]")),
      ).toBe(true);
      accessStatus = "local";
      failSave = false;
      await act(async () => {
        dom.window.dispatchEvent(new dom.window.Event("focus"));
        await nextFrame(dom);
      });
      await act(async () => {
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "s",
            ctrlKey: true,
            bubbles: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(saved).toBe(2);
      expect(
        Boolean(dom.window.document.querySelector("[data-changes-body]")),
      ).toBe(true);
      expect(
        dom.window.document.querySelector('[data-slot="sheet-footer"]'),
      ).toBeNull();
      await act(async () => {
        dom.window.document.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "Escape",
            bubbles: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(peekCloses).toBe(0);
      expect(
        dom.window.document.querySelectorAll('[role="dialog"]').length,
      ).toBe(1);
      expect(
        dom.window.document.querySelector<HTMLElement>("#origin-draft")!
          .textContent,
      ).toBe("preserved draft");
      await act(async () => {
        trigger.click();
        await nextFrame(dom);
      });
      await act(async () => {
        dom.window.document
          .querySelectorAll('[role="dialog"]')[1]!
          .querySelector<HTMLButtonElement>(`[aria-label="${peek_close()}"]`)!
          .click();
        await nextFrame(dom);
      });
      expect(peekCloses).toBe(0);
      expect(
        dom.window.document.querySelectorAll('[role="dialog"]').length,
      ).toBe(1);
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      release();
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
  test("aggregate Peek loads only expanded rows and preserves surviving focus, scope and save intent", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    await import("./text-diff");
    const reads: string[] = [];
    const statistics: string[][] = [];
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    let files = [
      "contract/README.md",
      "contract/manual.pdf",
      "contract/broken.md",
      "contract/image.png",
      "outside.md",
    ].map((path) => ({
      path,
      state: path.endsWith("manual.pdf")
        ? ("deleted" as const)
        : path.endsWith("image.png")
          ? ("untracked" as const)
          : ("modified" as const),
    }));
    let repositoryError = false;
    let itemError = true;
    mockNativeIpc(
      (command, args) => {
        if (command === "git_status") {
          if (repositoryError)
            throw new Error("Synthetic repository unavailable");
          return { ...base, files };
        }
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "aggregate-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_inspection_stats") {
          const input = args as { paths: string[]; generation: string };
          statistics.push(input.paths);
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: path.endsWith("pdf") ? null : 2,
              deletions: path.endsWith("pdf") ? null : 1,
            })),
          };
        }
        if (command === "git_working_tree_item") {
          const input = args as {
            path: string;
            scope: { kind: string; path: string };
          };
          reads.push(input.path);
          expect({ kind: input.scope.kind, path: input.scope.path }).toEqual({
            kind: "directory",
            path: "contract",
          });
          if (input.path.endsWith("broken.md") && itemError)
            throw new Error("Synthetic patch failure");
          return {
            ...input,
            generation: (args as { generation: string }).generation,
            state: input.path.endsWith("pdf")
              ? "binary"
              : input.path.endsWith("README.md")
                ? "text"
                : "no_content_diff",
            before: input.path.endsWith("README.md") ? "Before\n" : null,
            after: input.path.endsWith("README.md") ? "After\nAdded\n" : null,
            beforeBytes: 10,
            afterBytes: 20,
          };
        }
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { registerPageSaveOwner } = await import("@/features/git/editor");
    const { refreshGitStatus } = await import("@/features/git");
    const scopes: unknown[] = [];
    const { ThemeProvider } = await import("@/components/ui/theme-provider");
    let saveCurrent = 0;
    let failSave = true;
    const release = registerPageSaveOwner("/aggregate", "contract/README.md", {
      save: async () => {
        saveCurrent++;
        return null;
      },
      saveAll: async (scope) => {
        scopes.push(scope);
        if (failSave) throw new Error("Synthetic scoped failure");
        files = files.filter((file) => !file.path.startsWith("contract/"));
        await refreshGitStatus("/aggregate");
        return null;
      },
      sourceConflict: () => null,
    });
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const triggers = () => [
      ...doc.querySelectorAll<HTMLButtonElement>("[data-changes-item-trigger]"),
    ];
    const trigger = (path: string) =>
      triggers().find((node) => node.dataset.changesItemTrigger === path)!;
    const counts = (path: string) =>
      trigger(path).querySelector("[data-changes-stats]")?.textContent;
    const renderWithTheme = (theme: "dark" | "light" | "system") =>
      root.render(
        <ThemeProvider theme={theme} setTheme={() => {}}>
          <TooltipProvider>
            <ChangesControl
              origin="peek"
              target={{
                kind: "page",
                sourceShape: "directory",
                spacePath: "/aggregate",
                path: "contract/README.md",
                name: "Contract",
              }}
            />
          </TooltipProvider>
        </ThemeProvider>,
      );
    try {
      await act(async () => {
        renderWithTheme("dark");
        await nextFrame(dom);
      });
      await act(async () => {
        doc.querySelector<HTMLButtonElement>("[data-changes-trigger]")!.click();
        await nextFrame(dom);
      });
      expect(triggers().length).toBe(4);
      expect(reads).toEqual([]);
      expect(statistics).toEqual([
        [
          "contract/README.md",
          "contract/manual.pdf",
          "contract/broken.md",
          "contract/image.png",
        ],
      ]);
      expect(counts("contract/README.md")).toBe("−1+2");
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−3+6*",
      );
      expect(trigger("contract/manual.pdf").hasAttribute("title")).toBe(false);
      assert.ok(doc.querySelector('[data-slot="accordion"]'));
      expect(doc.querySelector("diffs-container")).toBeNull();
      expect(
        triggers().every(
          (node) => node.getAttribute("aria-expanded") === "false",
        ),
      ).toBe(true);
      await act(async () => {
        trigger("contract/README.md").click();
        await nextFrame(dom);
      });
      await act(async () => {
        trigger("contract/manual.pdf").click();
        await nextFrame(dom);
      });
      expect(reads).toEqual(["contract/README.md", "contract/manual.pdf"]);
      expect(counts("contract/README.md")).toBe("−1+2");
      assert.ok(
        doc
          .querySelector(
            '[data-changes-item="contract/README.md"] diffs-container',
          )
          ?.shadowRoot?.querySelector("pre"),
      );
      const diffContainer = doc.querySelector(
        '[data-changes-item="contract/README.md"] diffs-container',
      )!;
      const themeStyles = () =>
        [...diffContainer.shadowRoot!.querySelectorAll("style")].find((node) =>
          node.textContent?.includes("@layer rendered"),
        )?.textContent ?? "";
      expect(themeStyles().includes("color-scheme: dark;")).toBe(true);
      for (const theme of ["light", "dark", "system", "dark"] as const) {
        await act(async () => {
          renderWithTheme(theme);
          await nextFrame(dom);
        });
        expect(
          doc.querySelector(
            '[data-changes-item="contract/README.md"] diffs-container',
          ),
        ).toBe(diffContainer);
        expect(
          theme === "system"
            ? !themeStyles().includes("color-scheme:")
            : themeStyles().includes(`color-scheme: ${theme};`),
        ).toBe(true);
      }
      expect(reads).toEqual(["contract/README.md", "contract/manual.pdf"]);
      expect(
        triggers().filter(
          (node) => node.getAttribute("aria-expanded") === "true",
        ).length,
      ).toBe(2);
      await act(async () => {
        trigger("contract/README.md").click();
        await nextFrame(dom);
      });
      expect(trigger("contract/README.md").getAttribute("aria-expanded")).toBe(
        "false",
      );
      expect(
        doc.querySelector(
          '[data-changes-item="contract/README.md"] > div diffs-container',
        ),
      ).toBeNull();
      expect(trigger("contract/manual.pdf").getAttribute("aria-expanded")).toBe(
        "true",
      );
      expect(reads.length).toBe(2);
      expect(counts("contract/README.md")).toBe("−1+2");
      await selectChangeFilter(dom, "Modified");
      expect(triggers().map((node) => node.dataset.changesItemTrigger)).toEqual(
        ["contract/README.md", "contract/broken.md"],
      );
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−2+4",
      );
      expect(statistics.length).toBe(1);
      await selectChangeFilter(dom, "All files");
      expect(trigger("contract/manual.pdf").getAttribute("aria-expanded")).toBe(
        "true",
      );
      expect(statistics.length).toBe(1);
      await act(async () => {
        trigger("contract/README.md").click();
        await nextFrame(dom);
      });
      expect(reads).toEqual([
        "contract/README.md",
        "contract/manual.pdf",
        "contract/manual.pdf",
        "contract/README.md",
      ]);
      await act(async () => {
        trigger("contract/broken.md").click();
        await nextFrame(dom);
      });
      assert.ok(
        doc.querySelector(
          '[data-changes-item="contract/broken.md"] [role="alert"]',
        ),
      );
      expect(trigger("contract/manual.pdf").getAttribute("aria-expanded")).toBe(
        "true",
      );
      await act(async () => {
        itemError = false;
        doc
          .querySelector<HTMLButtonElement>(
            '[data-changes-item="contract/broken.md"] [role="alert"] button',
          )!
          .click();
        await nextFrame(dom);
      });
      expect(
        doc.querySelector(
          '[data-changes-item="contract/broken.md"] [role="alert"]',
        ),
      ).toBeNull();
      await act(async () => {
        trigger("contract/manual.pdf").focus();
        files = files.filter((file) => file.path !== "contract/README.md");
        await refreshGitStatus("/aggregate");
        await nextFrame(dom);
      });
      expect(doc.activeElement).toBe(trigger("contract/manual.pdf"));
      expect(trigger("contract/manual.pdf").getAttribute("aria-expanded")).toBe(
        "true",
      );
      expect(reads.includes("contract/image.png")).toBe(false);
      await act(async () => {
        files = files.filter((file) => file.path !== "contract/manual.pdf");
        await refreshGitStatus("/aggregate");
        await nextFrame(dom);
      });
      expect(doc.activeElement).toBe(trigger("contract/broken.md"));
      await act(async () => {
        repositoryError = true;
        await refreshGitStatus("/aggregate");
        await nextFrame(dom);
      });
      assert.ok(doc.querySelector('[data-changes-body] > [role="alert"]'));
      expect(
        doc.querySelector<HTMLButtonElement>(
          '[data-slot="sheet-footer"] button',
        )!.disabled,
      ).toBe(true);
      await act(async () => {
        repositoryError = false;
        doc
          .querySelector<HTMLButtonElement>(
            '[data-changes-body] > [role="alert"] button',
          )!
          .click();
        await nextFrame(dom);
      });
      const footer = () =>
        doc.querySelector<HTMLButtonElement>(
          '[data-slot="sheet-footer"] [data-changes-commit]',
        )!;
      await selectChangeFilter(dom, "Modified");
      await act(async () => {
        trigger("contract/broken.md").focus();
        files = files.map((file) =>
          file.path === "contract/broken.md"
            ? { ...file, state: "deleted" as const }
            : file,
        );
        await refreshGitStatus("/aggregate");
        await nextFrame(dom);
      });
      expect(triggers().length).toBe(0);
      expect(doc.activeElement).toBe(doc.querySelector("[data-changes-body]"));
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−0+0",
      );
      await selectChangeFilter(dom, "All files");
      expect(footer().textContent?.includes("Ctrl+Shift+S")).toBe(true);
      await act(async () => {
        footer().click();
        await nextFrame(dom);
      });
      expect(scopes.length).toBe(1);
      expect(scopes[0]).toEqual({
        nodePath: "contract/README.md",
        hasSchema: false,
        label: "folder",
        kind: "container",
        path: "contract",
      });
      expect(trigger("contract/broken.md").getAttribute("aria-expanded")).toBe(
        "true",
      );
      await act(async () => {
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", { key: "s", ctrlKey: true }),
        );
        await nextFrame(dom);
      });
      expect(saveCurrent).toBe(1);
      expect(scopes.length).toBe(1);
      await act(async () => {
        failSave = false;
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "s",
            ctrlKey: true,
            shiftKey: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(scopes.length).toBe(2);
      expect(scopes[1]).toEqual(scopes[0]);
      assert.ok(doc.querySelector('[role="dialog"]'));
      expect(doc.querySelector('[data-slot="sheet-footer"]')).toBeNull();
      expect(triggers()).toEqual([]);
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      release();
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("Space footer commits its bounded paths while ordinary Save current reaches the owner", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    let files = [
      { path: ".svode/config.json", state: "modified" },
      { path: "inline/note.md", state: "modified" },
      ...Array.from({ length: 48 }, (_, index) => ({
        path: `inline/note-${index}.md`,
        state: "modified",
      })),
      { path: "removed.md", state: "deleted" },
    ];
    const allPaths = files.map((file) => file.path);
    const initialFiles = files;
    const batches: number[] = [];
    let finishStats: (() => void) | undefined;
    const commits: unknown[] = [];
    mockNativeIpc(
      (command, args) => {
        if (command === "git_status") return { ...base, files };
        if (command === "git_inspection_stats") {
          const input = args as { paths: string[]; generation: string };
          batches.push(input.paths.length);
          const response = {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: path === "removed.md" ? 0 : 2,
              deletions: path === "removed.md" ? 9 : 1,
            })),
          };
          return input.paths.includes("removed.md")
            ? new Promise((resolve) => {
                finishStats = () => resolve(response);
              })
            : response;
        }
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "space-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_commit_paths") {
          commits.push(args);
          files = [];
          return { ...base, files };
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    let currentSurface = 0;
    const current = (event: KeyboardEvent) => {
      if (!event.defaultPrevented && !event.shiftKey && event.key === "s")
        currentSurface++;
    };
    dom.window.addEventListener("keydown", current);
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl
              target={{
                kind: "project",
                sourceShape: "directory",
                spacePath: "/root-scope",
                path: "README.md",
                name: "Project",
              }}
            />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      await act(async () => {
        dom.window.document
          .querySelector<HTMLButtonElement>("[data-changes-trigger]")!
          .click();
        await nextFrame(dom);
      });
      const doc = dom.window.document;
      expect(doc.querySelectorAll("[data-changes-item-trigger]").length).toBe(
        50,
      );
      expect(batches).toEqual([50, 1]);
      expect(doc.querySelector("[data-changes-summary]")).toBeNull();
      assert.ok(doc.querySelector('[data-changes-toolbar] [role="status"]'));
      await act(async () => {
        finishStats!();
        await nextFrame(dom);
      });
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−59+100",
      );
      expect(
        doc
          .querySelector('[data-changes-toolbar] [role="combobox"]')
          ?.textContent?.includes("51"),
      ).toBe(true);
      await selectChangeFilter(dom, "Deleted");
      expect(doc.querySelectorAll("[data-changes-item-trigger]").length).toBe(
        1,
      );
      expect(
        doc
          .querySelector("[data-changes-item-trigger]")
          ?.getAttribute("data-changes-item-trigger"),
      ).toBe("removed.md");
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−9+0",
      );
      await selectChangeFilter(dom, "Added");
      expect(doc.querySelectorAll("[data-changes-item-trigger]").length).toBe(
        0,
      );
      expect(
        doc
          .querySelector("[data-changes-body]")
          ?.textContent?.includes("No files of this type"),
      ).toBe(true);
      expect(doc.querySelector("[data-changes-summary]")?.textContent).toBe(
        "−0+0",
      );
      expect(batches).toEqual([50, 1]);
      await act(async () => {
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", { key: "s", ctrlKey: true }),
        );
        await nextFrame(dom);
      });
      expect(currentSurface).toBe(1);
      expect(commits).toEqual([]);
      await act(async () => {
        dom.window.document
          .querySelector<HTMLButtonElement>(
            '[data-slot="sheet-footer"] button',
          )!
          .click();
        await nextFrame(dom);
      });
      expect(commits.length).toBe(1);
      const committed = commits[0] as {
        spacePath: string;
        filePaths: string[];
      };
      expect({
        spacePath: committed.spacePath,
        filePaths: committed.filePaths,
      }).toEqual({
        spacePath: "/root-scope",
        filePaths: allPaths,
      });
      // DF-276 R1: ⇧⌘S without the Sheet commits the same set in one call.
      files = initialFiles;
      const { commitSaveScopeAndMaybeSync } =
        await import("@/features/git/editor");
      await act(async () => {
        await commitSaveScopeAndMaybeSync(
          "/root-scope",
          { kind: "space", path: "", label: "space" },
          [],
        );
      });
      expect(commits.length).toBe(2);
      expect((commits[1] as { filePaths: string[] }).filePaths).toEqual(
        committed.filePaths,
      );
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      dom.window.removeEventListener("keydown", current);
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
  test("a document file without an open editor shows and saves only that file", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    let files = [
      { path: "docs/report.pdf", state: "modified" },
      { path: "docs/notes.md", state: "modified" },
    ];
    const commits: unknown[] = [];
    const reads: string[] = [];
    mockNativeIpc(
      (command, args) => {
        if (command === "git_status") return { ...base, files };
        if (command === "git_inspection_stats") {
          const input = args as { paths: string[]; generation: string };
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: null,
              deletions: null,
            })),
          };
        }
        if (command === "git_working_tree_item") {
          reads.push((args as { path: string }).path);
          return {
            ...(args as object),
            state: "binary",
            before: null,
            after: null,
          };
        }
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "doc-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_commit_paths") {
          commits.push(args);
          files = files.filter((file) => file.path !== "docs/report.pdf");
          return { ...base, files };
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { fileChangesTarget } = await import("../model/scope");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl
              origin="peek"
              target={fileChangesTarget({
                spacePath: "/doc-space",
                projectPath: "/doc-space",
                path: "docs/report.pdf",
              })}
            />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      const doc = dom.window.document;
      const trigger = doc.querySelector<HTMLButtonElement>(
        "[data-changes-trigger]",
      )!;
      // One changed file of two in the repository.
      expect(trigger.textContent).toBe("1");
      expect(trigger.getAttribute("aria-label")?.includes("report.pdf")).toBe(
        true,
      );
      await act(async () => {
        trigger.click();
        await nextFrame(dom);
      });
      expect(doc.querySelector("[data-changes-item-trigger]")).toBeNull();
      expect([...new Set(reads)]).toEqual(["docs/report.pdf"]);
      await act(async () => {
        doc
          .querySelector<HTMLButtonElement>(
            '[data-slot="sheet-footer"] button',
          )!
          .click();
        await nextFrame(dom);
      });
      expect(
        commits.map((args) => (args as { filePaths: string[] }).filePaths),
      ).toEqual([["docs/report.pdf"]]);
      expect(doc.querySelector('[data-slot="sheet-footer"]')).toBeNull();
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
  test("save errors retain safe localized causes and optional parent failure preserves child success", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const originalLocale = getLocale();
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { ThemeProvider } = await import("@/components/ui/theme-provider");
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: true,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    const paths = ["Исследования/README.md", "zadachi-komplaens/a.md"];
    const changedFiles = () =>
      paths.map((path) => ({ path, state: "untracked" }));
    let files = changedFiles();
    let error: unknown = null;
    let parent: object | undefined;
    let finish: (() => void) | null = null;
    let delayed = false;
    const commits: unknown[] = [];
    const calls: string[] = [];
    const logs: unknown[][] = [];
    const originalError = console.error;
    console.error = (...args) => {
      logs.push(args);
    };
    mockNativeIpc(
      (command, args) => {
        calls.push(command);
        if (command === "git_status") return { ...base, files };
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "df118-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_inspection_stats") {
          const input = args as { paths: string[]; generation: string };
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: 1,
              deletions: 0,
            })),
          };
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        if (command === "git_commit_paths") {
          commits.push(args);
          const result = () => {
            if (error) throw error;
            files = [];
            return { ...base, files, parent };
          };
          return delayed
            ? new Promise((resolve, reject) => {
                finish = () => {
                  try {
                    resolve(result());
                  } catch (cause) {
                    reject(cause);
                  }
                };
              })
            : result();
        }
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const save = () =>
      doc.querySelector<HTMLButtonElement>(
        '[data-slot="sheet-footer"] [data-changes-commit]',
      )!;
    const alert = () =>
      doc.querySelector('[data-slot="sheet-footer"] [role="alert"]');
    const render = (theme: "light" | "dark") =>
      root.render(
        <ThemeProvider theme={theme} setTheme={() => {}}>
          <TooltipProvider>
            <ChangesControl
              origin="peek"
              target={{
                kind: "space",
                sourceShape: "directory",
                spacePath: "/df118",
                projectPath: "/df118-parent",
                path: "README.md",
                name: "Research",
              }}
            />
          </TooltipProvider>
        </ThemeProvider>,
      );
    try {
      await act(async () => {
        render("light");
        await nextFrame(dom);
      });
      await act(async () => {
        doc.querySelector<HTMLButtonElement>("[data-changes-trigger]")!.click();
        await nextFrame(dom);
      });
      const cases = [
        {
          stage: "prepare",
          reason: "command_failed",
          exitCode: 23,
          pathCount: 2,
          pathSample: paths[1],
        },
        {
          stage: "verify",
          reason: "paths_not_prepared",
          exitCode: null,
          pathCount: 1,
          pathSample: `Исследования/${"я".repeat(300)}.md`,
        },
        {
          repository: "Исследования",
          stage: "commit",
          cause: "hook",
          reason: "command_failed",
          exitCode: 1,
          pathCount: 2,
          pathSample: paths[0],
        },
      ];
      for (const locale of ["en", "ru"] as const) {
        await act(async () => {
          await setLocale(locale, { reload: false });
          render(locale === "en" ? "light" : "dark");
          await nextFrame(dom);
        });
        for (const cause of cases) {
          error = {
            kind: "git_save_failed",
            ...cause,
            stderr: "SECRET_HOOK",
            stdout: "SECRET_HOOK",
            message: "/Users/private/SECRET_HOOK",
          };
          await act(async () => {
            save().focus();
            save().click();
            await nextFrame(dom);
          });
          const content = alert()?.textContent ?? "";
          expect(
            content.includes(
              locale === "en"
                ? "Your changes remain available"
                : "Изменения остаются доступны",
            ),
          ).toBe(true);
          expect(
            content.includes(
              locale === "en"
                ? cause.stage === "prepare"
                  ? "Could not prepare"
                  : cause.stage === "verify"
                    ? "Could not confirm"
                    : "Could not create"
                : cause.stage === "prepare"
                  ? "Не удалось подготовить"
                  : cause.stage === "verify"
                    ? "Не удалось подтвердить"
                    : "Не удалось создать",
            ),
          ).toBe(true);
          if (cause.stage === "commit") {
            // The repository and the recognized cause are named.
            expect(content.includes("Исследования:")).toBe(true);
            expect(
              content.includes(
                locale === "en"
                  ? "A Git hook of the repository declined the operation."
                  : "Git hook репозитория отклонил операцию.",
              ),
            ).toBe(true);
          }
          expect(content.includes("SECRET_HOOK")).toBe(false);
          expect(content.includes("/Users/")).toBe(false);
          expect(doc.activeElement).toBe(save());
          expect(save().disabled).toBe(false);
          expect(
            doc.querySelectorAll("[data-changes-item-trigger]").length,
          ).toBe(2);
          if (cause.stage === "verify") {
            expect(content.includes("…")).toBe(true);
            expect(content.length < 600).toBe(true);
            expect(
              alert()
                ?.querySelector('[data-slot="alert-description"]')
                ?.className.includes("overflow-wrap:anywhere"),
            ).toBe(true);
          }
        }
        error = {
          kind: "git_command_failed",
          message: "SECRET_HOOK permission denied /Users/private",
        };
        await act(async () => {
          save().click();
          await nextFrame(dom);
        });
        expect(
          alert()?.textContent?.includes(
            locale === "en" ? "The cause is unknown" : "Причина не определена",
          ),
        ).toBe(true);
        expect(doc.body.textContent?.includes("SECRET_HOOK")).toBe(false);
        expect(calls.includes("repository_access_verify")).toBe(false);
      }
      delayed = true;
      error = null;
      parent = {
        repository: "/project",
        pointer: "pending",
        error: { kind: "repository_access_denied", status: "read_only" },
      };
      const before = commits.length;
      await act(async () => {
        save().click();
        save().click();
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "s",
            ctrlKey: true,
            shiftKey: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(commits.length).toBe(before + 1);
      expect(save().disabled).toBe(true);
      expect(alert()).toBeNull();
      await act(async () => {
        finish!();
        await nextFrame(dom);
      });
      expect(alert()).toBeNull();
      expect(doc.querySelector('[data-slot="sheet-footer"]')).toBeNull();
      const { useGitStore } = await import("@/features/git");
      expect(useGitStore.getState().publications["/df118"]?.child).toBe(
        "local",
      );
      expect(
        useGitStore.getState().publications["/df118"]?.parent.error?.status,
      ).toBe("read_only");
      await act(async () => {
        dom.window.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "s",
            ctrlKey: true,
            shiftKey: true,
          }),
        );
        await nextFrame(dom);
      });
      expect(commits.length).toBe(before + 1);
      assert.ok(doc.querySelector('[role="dialog"]'));
      expect(JSON.stringify(logs).includes("SECRET_HOOK")).toBe(false);
      useGitStore.getState().clear("/df118");
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      await setLocale(originalLocale, { reload: false });
      console.error = originalError;
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("the control stays a quiet icon until its scope has changes", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    let files: { path: string; state: string }[] = [];
    let failStatus = false;
    mockNativeIpc(
      (command) => {
        if (command === "git_status") {
          if (failStatus) throw new Error("Synthetic status failure");
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: files.length > 0,
            hasConflicts: false,
            tracking: null,
            files,
          };
        }
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "df103-quiet",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { refreshGitStatus } = await import("@/features/git");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const originalLocale = getLocale();
    const originalError = console.error;
    console.error = () => undefined;
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const trigger = () =>
      doc.querySelector<HTMLButtonElement>("[data-changes-trigger]")!;
    const refresh = async () => {
      await act(async () => {
        await refreshGitStatus("/df103-quiet");
        await nextFrame(dom);
      });
    };
    try {
      await setLocale("en", { reload: false });
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl
              target={{
                kind: "page",
                sourceShape: "file",
                spacePath: "/df103-quiet",
                path: "notes/plan.md",
                name: "Plan",
              }}
            />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("false");
      expect(trigger().dataset.size).toBe("icon-sm");
      expect(trigger().dataset.variant).toBe("outline");
      expect(trigger().className.includes("text-muted-foreground")).toBe(true);
      expect(trigger().getAttribute("aria-label")).toBe("No changes in Plan");
      expect(trigger().textContent).toBe("");
      expect(trigger().querySelector('[data-slot="badge"]')).toBeNull();

      files = [{ path: "other/readme.md", state: "modified" }];
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("false");

      files = [
        { path: "notes/plan.md", state: "modified" },
        { path: "other/readme.md", state: "modified" },
      ];
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("true");
      expect(trigger().dataset.size).toBe("sm");
      expect(trigger().dataset.variant).toBe("outline");
      expect(trigger().className.includes("text-muted-foreground")).toBe(false);
      expect(trigger().getAttribute("aria-label")).toBe("Changes in Plan: 1");
      expect(trigger().textContent).toBe("1");
      expect(trigger().querySelector('[data-slot="badge"]')?.textContent).toBe(
        "1",
      );
      expect(
        trigger()
          .querySelector('[data-slot="badge"]')
          ?.getAttribute("data-icon"),
      ).toBe("inline-end");

      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl
              origin="peek"
              target={{
                kind: "page",
                sourceShape: "file",
                spacePath: "/df103-quiet",
                path: "notes/plan.md",
                name: "Plan",
              }}
            />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      await refresh();
      expect(trigger().dataset.variant).toBe("ghost");
      expect(trigger().getAttribute("aria-label")).toBe("Changes in Plan: 1");
      expect(trigger().textContent).toBe("1");

      await setLocale("ru", { reload: false });
      files = [];
      await refresh();
      expect(trigger().getAttribute("aria-label")).toBe(
        "Нет изменений в «Plan»",
      );

      failStatus = true;
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("false");
      expect(trigger().getAttribute("aria-label")).toBe("Изменения в «Plan»");
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      await setLocale(originalLocale, { reload: false });
      console.error = originalError;
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("a status timeout names its repository and an incomplete list never claims a scope clean", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    let files: { path: string; state: string }[] = [
      { path: "contract/README.md", state: "modified" },
      { path: "contract/new.md", state: "untracked" },
      { path: "other.md", state: "modified" },
    ];
    let omittedFiles = 30_000;
    let failure: unknown = null;
    mockNativeIpc(
      (command, args) => {
        if (command === "git_status") {
          if (failure) throw failure;
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: true,
            hasConflicts: false,
            tracking: null,
            files,
            totalFiles: files.length + omittedFiles,
            omittedFiles,
          };
        }
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "df240-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_inspection_stats") {
          const input = args as { paths: string[]; generation: string };
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: 1,
              deletions: 0,
            })),
          };
        }
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { refreshGitStatus } = await import("@/features/git");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const originalLocale = getLocale();
    const originalDebug = console.debug;
    console.debug = () => undefined;
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const trigger = () =>
      doc.querySelector<HTMLButtonElement>("[data-changes-trigger]")!;
    const notice = () =>
      doc.querySelector("[data-changes-list-truncated]")?.textContent;
    const body = () => doc.querySelector("[data-changes-body]")!;
    const filterTrigger = () =>
      doc.querySelector('[data-changes-toolbar] [role="combobox"]')
        ?.textContent;
    const refresh = async () => {
      await act(async () => {
        await refreshGitStatus("/df240");
        await nextFrame(dom);
      });
    };
    try {
      await setLocale("en", { reload: false });
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl
              target={{
                kind: "page",
                sourceShape: "directory",
                spacePath: "/df240",
                path: "contract/README.md",
                name: "Contract",
              }}
            />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("true");
      expect(trigger().textContent).toBe("2+");
      expect(trigger().getAttribute("aria-label")).toBe(
        "Changes in Contract: 2+",
      );
      await act(async () => {
        trigger().click();
        await nextFrame(dom);
      });
      expect(notice()).toBe(
        "Showing the first 3 of 30,003 changes in the repository. Commit all also commits the hidden ones.",
      );
      expect(filterTrigger()).toBe("All files · 2+");
      expect(doc.querySelectorAll("[data-changes-item-trigger]").length).toBe(
        2,
      );
      expect(
        doc.querySelector<HTMLButtonElement>("[data-slot=sheet-footer] button")
          ?.disabled,
      ).toBe(false);

      await selectChangeFilter(dom, "Deleted");
      expect(filterTrigger()).toBe("Deleted · 0+");
      expect(body().textContent?.includes("No files of this type")).toBe(false);
      expect(Boolean(notice())).toBe(true);

      // The scope has no listed paths, yet the list omits others.
      files = [{ path: "other.md", state: "modified" }];
      await refresh();
      expect(trigger().dataset.changesDirty).toBe("false");
      expect(trigger().getAttribute("aria-label")).toBe("Changes in Contract");
      expect(body().textContent?.includes("No changes")).toBe(false);
      expect(notice()).toBe(
        "Showing the first 1 of 30,001 changes in the repository. Commit all also commits the hidden ones.",
      );

      omittedFiles = 0;
      await refresh();
      expect(trigger().getAttribute("aria-label")).toBe(
        "No changes in Contract",
      );
      expect(notice()).toBe(undefined);
      expect(body().textContent?.includes("No changes")).toBe(true);

      failure = {
        kind: "git_status_timed_out",
        message: "Git did not return the status of Research within 30 seconds",
        repository: "Research",
        seconds: 30,
      };
      await refresh();
      const alert = () => body().querySelector('[data-slot="alert"]');
      expect(
        alert()?.querySelector('[data-slot="alert-description"]')?.textContent,
      ).toBe(
        "Git did not return the status of Research within 30 seconds. Retry later.",
      );
      expect(trigger().getAttribute("aria-label")).toBe("Changes in Contract");
      expect(body().textContent?.includes("No changes")).toBe(false);

      await setLocale("ru", { reload: false });
      await refresh();
      expect(
        alert()?.querySelector('[data-slot="alert-description"]')?.textContent,
      ).toBe("Git не вернул статус «Research» за 30 секунд. Повторите позже.");
      await setLocale("en", { reload: false });

      failure = new Error("Synthetic status failure");
      await refresh();
      expect(
        alert()?.querySelector('[data-slot="alert-description"]')?.textContent,
      ).toBe("Repository status is unavailable. Retry to update the list.");

      failure = null;
      omittedFiles = 5;
      await act(async () => {
        alert()!.querySelector("button")!.click();
        await nextFrame(dom);
        await nextFrame(dom);
      });
      expect(
        alert()?.hasAttribute("data-changes-list-truncated") ?? false,
      ).toBe(true);
      expect(notice()).toBe(
        "Showing the first 1 of 6 changes in the repository. Commit all also commits the hidden ones.",
      );
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      await setLocale(originalLocale, { reload: false });
      console.debug = originalDebug;
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("switching Changes targets and sessions discards prior errors and late recovery", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { registerPageSaveOwner } = await import("@/features/git/editor");
    mockNativeIpc(
      (command, args) => {
        if (command === "git_status")
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: true,
            hasConflicts: false,
            tracking: null,
            files: ["old.md", "new.md"].map((path) => ({
              path,
              state: "modified",
            })),
          };
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "df118-switch",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_working_tree_item")
          return {
            ...(args as object),
            state: "no_content_diff",
            before: "same",
            after: "same",
          };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    let rejectOld: ((error: unknown) => void) | null = null;
    let newSaves = 0;
    const releases = [
      registerPageSaveOwner("/df118-switch", "old.md", {
        save: () =>
          new Promise((_, reject) => {
            rejectOld = reject;
          }),
        saveAll: async () => null,
        sourceConflict: () => null,
      }),
      registerPageSaveOwner("/df118-switch", "new.md", {
        save: async () => {
          newSaves++;
          throw {
            kind: "git_save_failed",
            stage: "prepare",
            reason: "paths_not_prepared",
            pathCount: 1,
            pathSample: "new.md",
          };
        },
        saveAll: async () => null,
        sourceConflict: () => null,
      }),
    ];
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const render = (path: string, sessionKey = 1) =>
      root.render(
        <TooltipProvider>
          <ChangesControl
            target={{
              kind: "page",
              sourceShape: "file",
              spacePath: "/df118-switch",
              path,
              name: path,
              sessionKey,
            }}
          />
        </TooltipProvider>,
      );
    const save = () =>
      doc.querySelector<HTMLButtonElement>(
        '[data-slot="sheet-footer"] [data-changes-commit]',
      )!;
    const alert = () =>
      doc.querySelector('[data-slot="sheet-footer"] [role="alert"]');
    try {
      await act(async () => {
        render("old.md");
        await nextFrame(dom);
      });
      await act(async () => {
        doc.querySelector<HTMLButtonElement>("[data-changes-trigger]")!.click();
        await nextFrame(dom);
      });
      await act(async () => {
        save().click();
        await nextFrame(dom);
      });
      expect(save().disabled).toBe(true);
      await act(async () => {
        render("new.md");
        await nextFrame(dom);
      });
      assert.ok(doc.querySelector('[role="dialog"]'));
      expect(save().disabled).toBe(false);
      await act(async () => {
        save().click();
        await nextFrame(dom);
      });
      expect(alert()?.textContent?.includes("new.md")).toBe(true);
      await act(async () => {
        rejectOld!({
          kind: "git_save_partial",
          cause: {
            kind: "repository_access_denied",
            repositoryId: "df118-switch",
            status: "read_only",
            reason: "auth_required",
          },
        });
        await nextFrame(dom);
      });
      expect(alert()?.textContent?.includes("new.md")).toBe(true);
      expect(alert()?.textContent?.includes("Content saved")).toBe(false);
      expect(
        doc.querySelectorAll(
          '[data-slot="sheet-footer"] button:not([data-commit-with-agent])',
        ).length,
      ).toBe(1);
      await act(async () => {
        render("new.md", 2);
        await nextFrame(dom);
      });
      expect(alert()).toBeNull();
      expect(save().disabled).toBe(false);
      await act(async () => {
        save().click();
        await nextFrame(dom);
      });
      expect(newSaves).toBe(2);
      await act(async () => {
        render("old.md", 3);
        await nextFrame(dom);
      });
      expect(alert()).toBeNull();
      await act(async () => {
        render("new.md", 2);
        await nextFrame(dom);
      });
      expect(alert()).toBeNull();
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      releases.forEach((release) => release());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("a source conflict of an open Page refuses the commit and leads from the Alert to its version choice", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    let files = [
      { path: "notes/alpha.md", state: "modified" },
      { path: "notes/bravo.md", state: "modified" },
      { path: "other.md", state: "modified" },
    ];
    const commits: string[] = [];
    mockNativeIpc(
      (command) => {
        if (command === "git_status") return { ...base, files };
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "df223-repo",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_working_tree_item") return null;
        if (command === "git_inspection_stats")
          return { generation: "", items: [] };
        if (command.startsWith("git_commit_")) {
          commits.push(command);
          files = [];
          return { ...base, files };
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { explicitCommitRefusal, registerPageSaveOwner } =
      await import("@/features/git/editor");
    const space = "/df223";
    let conflicted = true;
    const choices: string[] = [];
    const owner = (path: string, title: string) =>
      registerPageSaveOwner(space, path, {
        // The editor owner decides with the same predicate before writing.
        save: async () =>
          explicitCommitRefusal(space, { kind: "file", path, label: "page" }),
        saveAll: async (scope) =>
          explicitCommitRefusal(
            space,
            scope ?? { kind: "file", path, label: "page" },
          ),
        sourceConflict: () =>
          conflicted
            ? { title, chooseVersion: () => choices.push(title) }
            : null,
      });
    const releases = [
      owner("notes/bravo.md", "Bravo"),
      owner("notes/charlie.md", "Charlie"),
    ];
    const root = createRoot(dom.window.document.getElementById("app")!);
    const doc = dom.window.document;
    const render = (target: Parameters<typeof ChangesControl>[0]["target"]) =>
      act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl target={target} />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
    const button = (text: string) =>
      [...doc.querySelectorAll<HTMLButtonElement>("button")].find((node) =>
        node.textContent?.startsWith(text),
      )!;
    const click = (node: HTMLElement) =>
      act(async () => {
        node.click();
        await nextFrame(dom);
        await nextFrame(dom);
      });
    const alert = () =>
      doc.querySelector("[data-changes-commit-refused]")?.textContent ?? null;
    const refusalText =
      "Nothing was committed: the file of “Bravo” changed outside Svode and your text isn't written yet. Choose a version, then try again.Choose version";
    try {
      // The open Page: its owner refuses before writing.
      await render({
        kind: "page",
        sourceShape: "file",
        spacePath: space,
        path: "notes/bravo.md",
        name: "bravo.md",
      });
      await click(doc.querySelector<HTMLElement>("[data-changes-trigger]")!);
      await click(button("Commit"));
      expect(alert()).toBe(refusalText);
      expect(commits).toEqual([]);
      expect(
        doc.querySelector('[data-slot="alert"][class*="destructive"]'),
      ).toBeNull();
      // Saving stays available, and the choice leaves "Changes" first.
      expect(button("Commit").disabled).toBe(false);
      await click(button("Choose version"));
      expect(doc.querySelector("[data-changes-commit-refused]")).toBeNull();
      expect(doc.querySelector('[data-slot="sheet-content"]')).toBeNull();
      expect(choices).toEqual(["Bravo"]);

      // A folder without an owner: the area holds the Page, the first by path.
      await render({
        kind: "owner",
        sourceShape: "directory",
        spacePath: space,
        path: "notes/README.md",
        name: "notes",
      });
      await click(doc.querySelector<HTMLElement>("[data-changes-trigger]")!);
      await click(button("Commit all"));
      expect(alert()).toBe(refusalText);
      expect(commits).toEqual([]);
      await click(button("Choose version"));
      expect(choices).toEqual(["Bravo", "Bravo"]);

      // The Space: refused while the conflict is open, committed as usual after.
      await render({
        kind: "space",
        sourceShape: "directory",
        spacePath: space,
        path: "README.md",
        name: "Space",
      });
      await click(doc.querySelector<HTMLElement>("[data-changes-trigger]")!);
      await click(button("Commit all"));
      expect(alert()).toBe(refusalText);
      expect(commits).toEqual([]);
      conflicted = false;
      await click(button("Commit all"));
      expect(alert()).toBeNull();
      expect(commits).toEqual(["git_commit_paths"]);
    } finally {
      releases.forEach((release) => release());
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("a chat session's Changes show and commit only the work of its turns", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      hasConflicts: false,
      tracking: null,
    };
    const files: Record<string, { path: string; state: string }[]> = {
      "/p": [
        { path: "notes/a.md", state: "modified" },
        { path: "README.md", state: "modified" },
      ],
      "/p/docs": [{ path: "b.md", state: "modified" }],
    };
    const commits: { spacePath: string; filePaths: string[] }[] = [];
    const docsRepository = "repo-docs";
    let duringRootCommit: (() => void) | undefined;
    mockNativeIpc(
      (command, args) => {
        const input = args as {
          spacePath: string;
          filePaths: string[];
          paths: string[];
          generation: string;
        };
        if (command === "git_status")
          return { ...base, files: files[input.spacePath] ?? [] };
        if (command === "git_inspection_stats")
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: 1,
              deletions: 0,
            })),
          };
        if (command === "repository_access_get")
          return {
            status: "local",
            // An Inline Space shares the project's repository.
            repositoryId:
              input.spacePath === "/p/docs" ? docsRepository : "repo-root",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_commit_paths") {
          commits.push({
            spacePath: input.spacePath,
            filePaths: input.filePaths,
          });
          files[input.spacePath] = (files[input.spacePath] ?? []).filter(
            (file) => !input.filePaths.includes(file.path),
          );
          if (input.spacePath === "/p") duringRootCommit?.();
          return { ...base, files: files[input.spacePath] };
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const session = (
      work: { spaceId: string; spacePath: string; path: string }[],
    ) => ({
      kind: "session" as const,
      sourceShape: "directory" as const,
      spacePath: "/p",
      projectPath: "/p",
      path: "",
      name: "Project",
      work: { files: work, spaceKind: "project" as const },
    });
    const doc = dom.window.document;
    const root = createRoot(doc.getElementById("app")!);
    const render = async (target: ReturnType<typeof session>) => {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl target={target} />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
    };
    const click = (node: HTMLElement) =>
      act(async () => {
        node.click();
        await nextFrame(dom);
        await nextFrame(dom);
      });
    const button = (text: string) =>
      [...doc.querySelectorAll<HTMLButtonElement>("button")].find((node) =>
        node.textContent?.startsWith(text),
      )!;
    const items = () =>
      [...doc.querySelectorAll<HTMLElement>("[data-changes-item-trigger]")].map(
        (node) => node.dataset.changesItemTrigger,
      );
    try {
      // One Space: the uncommitted work, then the rest of the Space.
      await render(
        session([
          { spaceId: "root", spacePath: "/p", path: "notes/a.md" },
          { spaceId: "root", spacePath: "/p", path: "notes/clean.md" },
        ]),
      );
      const trigger = doc.querySelector<HTMLElement>("[data-changes-trigger]")!;
      expect(trigger.getAttribute("aria-label")).toBe("Session changes: 1");
      await click(trigger);
      expect(items()).toEqual(["notes/a.md"]);
      expect(doc.querySelector("[data-changes-session-section]")).toBeNull();
      const outside = () =>
        doc.querySelector<HTMLElement>("[data-changes-session-outside]");
      expect(outside()?.textContent).toBe("More in Space Project: 1");
      await click(button("Commit all"));
      expect(commits).toEqual([{ spacePath: "/p", filePaths: ["notes/a.md"] }]);
      expect(items()).toEqual([]);
      // Committed, the work is clean and the Space still has the rest.
      expect(outside()?.textContent).toBe("More in Space Project: 1");
      await click(outside()!);
      expect(items()).toEqual(["README.md"]);
      expect(outside()).toBeNull();
      await act(async () => {
        doc.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "Escape",
            bubbles: true,
          }),
        );
        await nextFrame(dom);
      });

      // Two repositories: one section each; the row needs uncommitted outside.
      files["/p"] = [{ path: "notes/a.md", state: "modified" }];
      commits.length = 0;
      const { refreshGitStatus } = await import("@/features/git");
      await act(async () => {
        await refreshGitStatus("/p");
      });
      const work = [
        { spaceId: "root", spacePath: "/p", path: "notes/a.md" },
        { spaceId: "docs", spacePath: "/p/docs", path: "b.md" },
      ];
      await render(session(work));
      const reopened = doc.querySelector<HTMLElement>(
        "[data-changes-trigger]",
      )!;
      const sections = () =>
        [
          ...doc.querySelectorAll<HTMLElement>(
            "[data-changes-session-section]",
          ),
        ].map((node) => node.dataset.changesSessionSection);
      // The statuses and repositories of both Spaces are read as it mounts.
      for (
        let frame = 0;
        frame < 20 &&
        reopened.getAttribute("aria-label") !== "Session changes: 2";
        frame++
      ) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
      expect(reopened.getAttribute("aria-label")).toBe("Session changes: 2");
      await click(reopened);
      expect(sections()).toEqual(["repo-root", "repo-docs"]);
      expect(
        doc.querySelectorAll("[data-changes-session-repository]").length,
      ).toBe(2);
      expect(items()).toEqual(["notes/a.md", "b.md"]);
      expect(outside()).toBeNull();
      const { useGitStore } = await import("@/features/git");
      duringRootCommit = () => {
        // An ordinary read of the same paths keeps the original intent.
        useGitStore.getState().applyStatus("/p/docs", staged("b.md"));
      };
      await click(button("Commit all"));
      expect(commits).toEqual([
        { spacePath: "/p", filePaths: ["notes/a.md"] },
        { spacePath: "/p/docs", filePaths: ["b.md"] },
      ]);
      commits.length = 0;
      await act(async () => {
        useGitStore.getState().applyStatus("/p", staged("notes/a.md"));
        useGitStore.getState().applyStatus("/p/docs", staged("b.md"));
      });
      duringRootCommit = () => {
        // After a reconnect, the remaining Space needs a new explicit action.
        useGitStore.getState().invalidateStatus("/p/docs", "refresh");
        useGitStore.getState().applyStatus("/p/docs", staged("b.md"));
      };
      await click(button("Commit all"));
      expect(commits).toEqual([{ spacePath: "/p", filePaths: ["notes/a.md"] }]);
      expect(items()).toEqual(["b.md"]);
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("a session's Changes name the kind of a conflicted file in every repository", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const base = {
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: true,
      tracking: null,
    };
    const files: Record<string, { path: string; state: string }[]> = {
      "/p": [{ path: "notes/a.md", state: "modified" }],
      "/p/docs": [{ path: "data.yaml", state: "conflict" }],
    };
    const kindReads: string[] = [];
    mockNativeIpc(
      (command, args) => {
        const input = args as {
          spacePath: string;
          paths: string[];
          generation: string;
        };
        if (command === "git_status")
          return {
            ...base,
            hasConflicts: input.spacePath === "/p/docs",
            files: files[input.spacePath] ?? [],
          };
        if (command === "git_inspection_stats")
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: null,
              deletions: null,
            })),
          };
        if (command === "git_conflict_kinds") {
          kindReads.push(input.spacePath);
          return input.spacePath === "/p/docs"
            ? [{ path: "data.yaml", kind: "text" }]
            : [];
        }
        if (command === "git_resolve_conflict_file")
          return {
            type: "unresolved",
            path: "data.yaml",
            finding: { type: "unreadable", message: "duplicate key" },
          };
        if (command === "git_conflict_file")
          return {
            path: "data.yaml",
            kind: "text",
            version: "v1",
            content: "a\n<<<<<<< ours\nb\n=======\nc\n>>>>>>> theirs\n",
            places: {
              type: "places",
              places: [{ startLine: 1, endLine: 5, ours: "b", theirs: "c" }],
            },
            ours: true,
            theirs: true,
            binary: false,
            changes: null,
          };
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId:
              input.spacePath === "/p/docs" ? "repo-docs" : "repo-root",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { ThemeProvider } = await import("@/components/ui/theme-provider");
    const m = await import("@/paraglide/messages.js");
    const doc = dom.window.document;
    const root = createRoot(doc.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <ThemeProvider theme="light" setTheme={() => {}}>
            <TooltipProvider>
              <ChangesControl
                target={{
                  kind: "session",
                  sourceShape: "directory",
                  spacePath: "/p",
                  projectPath: "/p",
                  path: "",
                  name: "Project",
                  work: {
                    files: [
                      { spaceId: "root", spacePath: "/p", path: "notes/a.md" },
                      {
                        spaceId: "docs",
                        spacePath: "/p/docs",
                        path: "data.yaml",
                      },
                    ],
                    spaceKind: "project",
                  },
                }}
              />
            </TooltipProvider>
          </ThemeProvider>,
        );
        await nextFrame(dom);
      });
      const trigger = doc.querySelector<HTMLElement>("[data-changes-trigger]")!;
      for (
        let frame = 0;
        frame < 20 &&
        trigger.getAttribute("aria-label") !== "Session changes: 2";
        frame++
      ) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
      await act(async () => {
        trigger.click();
        await nextFrame(dom);
      });
      for (
        let frame = 0;
        frame < 20 && !doc.querySelector("[data-changes-conflict-kind]");
        frame++
      ) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
      expect(
        doc.querySelectorAll("[data-changes-session-section]").length,
      ).toBe(2);
      assert.ok(kindReads.includes("/p/docs"));
      const badge = doc.querySelector<HTMLElement>(
        "[data-changes-conflict-kind=text]",
      )!;
      expect(badge.textContent).toBe(m.git_conflict_kind_text());
      // The conflicted file opens as in the list of a scope.
      await act(async () => {
        doc
          .querySelector<HTMLElement>(
            "[data-changes-item-trigger='data.yaml']",
          )!
          .click();
        await nextFrame(dom);
      });
      for (
        let frame = 0;
        frame < 200 && !doc.querySelector("[data-conflict-place]");
        frame++
      ) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
      // The same view of places: text actions in the slot of the place, and
      // a choice shows the text of its side with its mark.
      const place = doc.querySelector<HTMLElement>("[data-conflict-place]")!;
      expect(
        Array.from(place.querySelectorAll("button")).map(
          (button) => button.textContent,
        ),
      ).toEqual([
        m.changes_conflict_accept_ours(),
        m.changes_conflict_accept_theirs(),
        m.changes_conflict_accept_both(),
      ]);
      expect(doc.querySelector("[data-slot=toggle-group]")).toBe(null);
      // The only place applies at once; a result that does not read keeps
      // the choice shown with its mark and «Изменить».
      await act(async () => {
        place
          .querySelector<HTMLElement>("[data-conflict-choice=ours]")!
          .click();
        await nextFrame(dom);
      });
      for (
        let frame = 0;
        frame < 200 && !doc.querySelector("[data-conflict-accepted]");
        frame++
      ) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
      assert.ok(doc.querySelector("[data-conflict-problem=unreadable]"));
      const mark = doc.querySelector<HTMLElement>("[data-conflict-accepted]")!;
      expect(mark.getAttribute("data-conflict-accepted")).toBe("ours");
      expect(mark.textContent).toBe(
        m.changes_conflict_accepted_ours() +
          "|" +
          m.changes_conflict_change_choice(),
      );
    } finally {
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }, 30000);

  test("«Commit with agent» puts the window's request into the session's composer or a new chat, and says why it is unavailable", async () => {
    const dom = createDom();
    const restore = installDomGlobals(dom);
    const files: Record<string, { path: string; state: string }[]> = {
      "/p": [
        { path: "notes/a.md", state: "modified" },
        { path: "README.md", state: "modified" },
      ],
    };
    const asked: { spacePath: string; paths: string[] }[] = [];
    let holdGroups: Promise<void> | undefined;
    mockNativeIpc(
      (command, args) => {
        const input = args as {
          spacePath: string;
          paths: string[];
          generation: string;
        };
        if (command === "git_status")
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: true,
            hasConflicts: false,
            tracking: null,
            files: files[input.spacePath] ?? [],
          };
        if (command === "git_inspection_stats")
          return {
            generation: input.generation,
            items: input.paths.map((path) => ({
              path,
              additions: 1,
              deletions: 0,
            })),
          };
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "repo-root",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            lastKnownStatus: null,
            reason: null,
          };
        if (command === "git_uncommitted_groups") {
          asked.push({ spacePath: input.spacePath, paths: input.paths });
          const result = {
            repository: "/p",
            groups: input.paths.map((path) => ({
              kind: "page",
              header: `${path}: edit of section`,
              facts: [],
              paths: [path],
              hidden: [],
            })),
          };
          return holdGroups ? holdGroups.then(() => result) : result;
        }
        if (command === "git_get_user_policy") return { autoSync: false };
        throw new Error(`Unexpected ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { ChangesControl } = await import("./changes-control");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { registerAgentRequests } = await import("@/features/git/app-shell");
    const m = await import("@/paraglide/messages.js");
    let available = false;
    const submitted: unknown[] = [];
    const release = registerAgentRequests({
      available: async () => available,
      submit: async (request) => {
        submitted.push(request);
        return true;
      },
    });
    const doc = dom.window.document;
    const root = createRoot(doc.getElementById("app")!);
    const render = async (
      target: Parameters<typeof ChangesControl>[0]["target"],
    ) => {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChangesControl target={target} />
          </TooltipProvider>,
        );
        await nextFrame(dom);
      });
    };
    const settle = async () => {
      for (let frame = 0; frame < 6; frame++) {
        await act(async () => {
          await nextFrame(dom);
        });
      }
    };
    const toggle = async () => {
      await act(async () => {
        doc.querySelector<HTMLElement>("[data-changes-trigger]")!.click();
        await nextFrame(dom);
      });
      await settle();
    };
    const close = async () => {
      await act(async () => {
        doc.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "Escape",
            bubbles: true,
          }),
        );
        await nextFrame(dom);
      });
      await settle();
    };
    const agentButton = () =>
      doc.querySelector<HTMLButtonElement>("[data-commit-with-agent]");
    const space = {
      kind: "space" as const,
      sourceShape: "directory" as const,
      spacePath: "/p",
      projectPath: "/p",
      path: "",
      name: "Project",
    };
    try {
      // No chat session can open: the action says why.
      await render(space);
      await toggle();
      expect(agentButton()?.textContent).toBe(m.changes_commit_with_agent());
      expect(agentButton()?.disabled).toBe(true);
      expect(
        doc
          .querySelector("[data-commit-with-agent-reason]")
          ?.getAttribute("aria-label"),
      ).toBe(
        `${m.changes_commit_with_agent()}. ${m.changes_commit_with_agent_unavailable()}`,
      );
      // It sits right of the commit button in one row.
      expect(
        doc
          .querySelector("[data-commit-with-agent-reason]")
          ?.previousElementSibling?.textContent?.startsWith(
            m.changes_save_all(),
          ),
      ).toBe(true);
      await close();

      // Outside a session window the request goes to a new chat session.
      available = true;
      await toggle();
      expect(agentButton()?.disabled).toBe(false);
      expect(
        agentButton()!.previousElementSibling?.textContent?.startsWith(
          m.changes_save_all(),
        ),
      ).toBe(true);
      const { useGitStore, refreshGitStatus } = await import("@/features/git");
      for (const recovery of ["pending", "reconnected", "changed"] as const) {
        const delay = Promise.withResolvers<void>();
        holdGroups = delay.promise;
        await act(async () => {
          agentButton()!.click();
          await nextFrame(dom);
        });
        expect(asked.length).toBe(1);
        await act(async () => {
          if (recovery === "changed") {
            useGitStore.getState().applyStatus("/p", staged("different.md"));
          } else {
            useGitStore.getState().invalidateStatus("/p", "refresh");
            if (recovery === "reconnected") await refreshGitStatus("/p");
          }
          delay.resolve();
          await nextFrame(dom);
        });
        expect(submitted).toEqual([]);
        expect(agentButton()).toBeTruthy();
        await act(async () => {
          await refreshGitStatus("/p");
        });
        asked.length = 0;
      }
      const sameList = Promise.withResolvers<void>();
      holdGroups = sameList.promise;
      await act(async () => {
        agentButton()!.click();
        // An ordinary read on this channel can return the same list.
        await refreshGitStatus("/p");
        sameList.resolve();
        await nextFrame(dom);
      });
      await settle();
      expect(asked).toEqual([
        { spacePath: "/p", paths: ["notes/a.md", "README.md"] },
      ]);
      expect(submitted.length).toBe(1);
      const request = submitted[0] as {
        spacePath: string;
        sessionId: string | null;
        text: string;
        mark: string;
      };
      expect(request.spacePath).toBe("/p");
      expect(request.sessionId).toBeNull();
      expect(request.mark).toBe("agent_commits");
      expect(
        request.text.includes(
          m.agent_commit_request_repository({ path: "/p" }),
        ),
      ).toBe(true);
      expect(request.text.includes("1. notes/a.md: edit of section")).toBe(
        true,
      );
      expect(request.text.includes("`README.md`")).toBe(true);
      expect(
        request.text.includes(m.agent_commit_request_rule_no_publish()),
      ).toBe(true);
      // The window closed for the composer; nothing was committed.
      expect(doc.querySelector("[data-commit-with-agent]")).toBeNull();

      // In a chat session window it goes to that session's composer, with
      // only the work of the session.
      asked.length = 0;
      await render({
        ...space,
        kind: "session",
        work: {
          files: [{ spaceId: "root", spacePath: "/p", path: "notes/a.md" }],
          spaceKind: "project",
          sessionId: "codex:s1",
        },
      });
      await toggle();
      await act(async () => {
        agentButton()!.click();
        await nextFrame(dom);
      });
      await settle();
      expect(asked).toEqual([{ spacePath: "/p", paths: ["notes/a.md"] }]);
      expect(submitted.length).toBe(2);
      const inSession = submitted[1] as { sessionId: string; text: string };
      expect(inSession.sessionId).toBe("codex:s1");
      expect(inSession.text.includes("README.md")).toBe(false);

      // Without changes there is nothing to commit with the agent.
      files["/p"] = [];
      await act(async () => {
        await refreshGitStatus("/p");
      });
      await render(space);
      await toggle();
      expect(agentButton()).toBeNull();
    } finally {
      release();
      await act(async () => {
        root.unmount();
        await nextFrame(dom);
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
}

const timeout = {
  kind: "git_status_timed_out",
  repository: "Research",
  seconds: 30,
};

function staged(...paths: string[]): GitStatus {
  return {
    branch: "main",
    ahead: 0,
    behind: 0,
    tracking: null,
    hasStaged: paths.length > 0,
    hasUnstaged: false,
    hasConflicts: false,
    files: paths.map((path) => ({ path, state: "modified" })),
    totalFiles: paths.length,
    omittedFiles: 0,
  };
}

async function reconciliationFixture(locale: "en" | "ru") {
  const dom = createDom();
  const restore = installDomGlobals(dom);
  const doc = dom.window.document;
  const root = createRoot(doc.getElementById("app")!);
  const project = "/df425";
  const neighbor = project + "/Neighbor";
  const reads: string[] = [];
  const commands: string[] = [];
  const answers = new Map<string, GitStatus | Promise<GitStatus>>();
  mockNativeIpc(
    (command, args) => {
      const input = args as {
        spacePath: string;
        paths: string[];
        generation: string;
      };
      if (command === "git_status") {
        reads.push(input.spacePath);
        return answers.get(input.spacePath);
      }
      if (command === "repository_access_get")
        return {
          status: "local",
          repositoryId: input.spacePath,
          generation: 1,
          checkedAt: null,
          expiresAt: null,
          lastKnownStatus: null,
          reason: null,
        };
      if (command === "git_inspection_stats")
        return {
          generation: input.generation,
          items: input.paths.map((path) => ({
            path,
            additions: 0,
            deletions: 0,
          })),
        };
      if (command === "git_working_tree_item")
        return {
          ...input,
          state: "no_content_diff",
          before: "same",
          after: "same",
        };
      commands.push(command);
      throw new Error(`Unexpected ${command}`);
    },
    { shouldMockEvents: true },
  );
  const { ChangesControl, ChangesWindow } = await import("./changes-control");
  const { FileGitIndicatorIcon, SpaceGitActivityIndicator } =
    await import("@/features/git/sidebar");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { registerAgentRequests } = await import("@/features/git/app-shell");
  const { useGitStore } = await import("@/features/git");
  const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
  const m = await import("@/paraglide/messages.js");
  const originalLocale = getLocale();
  await setLocale(locale, { reload: false });
  const release = registerAgentRequests({
    available: async () => true,
    submit: async () => {
      commands.push("submit");
      return true;
    },
  });
  const step = (run: () => void | Promise<void>) =>
    act(async () => {
      await run();
      await nextFrame(dom);
    });
  const body = () => doc.querySelector<HTMLElement>("[data-changes-body]")!;
  const button = (selector: string) =>
    doc.querySelector<HTMLButtonElement>(selector)!;
  const commit = () => button("[data-changes-commit]");
  const agent = () => button("[data-commit-with-agent]");
  const shortcut = (shiftKey: boolean) => {
    for (const modifier of ["metaKey", "ctrlKey"]) {
      const event = new dom.window.KeyboardEvent("keydown", {
        key: "s",
        [modifier]: true,
        shiftKey,
        cancelable: true,
      });
      dom.window.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
    }
  };
  return {
    dom,
    doc,
    m,
    project,
    neighbor,
    reads,
    commands,
    answers,
    step,
    commit,
    agent,
    shortcut,
    body,
    trigger: () => button("[data-changes-trigger]"),
    row: (path: string) => button(`[data-changes-item-trigger="${path}"]`),
    filter: () =>
      button('[data-changes-toolbar] [role="combobox"]').textContent,
    mount: (origin: "main" | "peek" | "session" | "window", sidebar = false) =>
      step(() => {
        const scope = {
          projectPath: project,
          spacePath: project,
          name: "README",
        };
        root.render(
          <TooltipProvider>
            {sidebar && (
              <aside>
                <div data-marker="root">
                  <SpaceGitActivityIndicator
                    spacePath={project}
                    loading={false}
                  />
                </div>
                <div data-marker="folder">
                  <FileGitIndicatorIcon
                    spacePath={project}
                    filePath="folder/README.md"
                    isContainer
                  />
                </div>
                <div data-marker="file">
                  <FileGitIndicatorIcon
                    spacePath={project}
                    filePath="folder/Diary.md"
                  />
                </div>
                <div data-marker="neighbor">
                  <FileGitIndicatorIcon
                    spacePath={neighbor}
                    filePath="folder/Diary.md"
                  />
                </div>
                <div data-marker="editor">
                  <FileGitIndicatorIcon
                    spacePath={project}
                    filePath="draft.md"
                    pendingWrite
                  />
                </div>
              </aside>
            )}
            {origin === "window" ? (
              <ChangesWindow
                open
                onOpenChange={() => {}}
                target={{
                  ...scope,
                  kind: "page",
                  sourceShape: "file",
                  path: "Diary.md",
                }}
              />
            ) : origin === "session" ? (
              <ChangesControl
                target={{
                  ...scope,
                  kind: "session",
                  sourceShape: "directory",
                  path: "",
                  work: {
                    spaceKind: "project",
                    files: [
                      { spaceId: "root", spacePath: project, path: "Diary.md" },
                      {
                        spaceId: "neighbor",
                        spacePath: neighbor,
                        path: "Other.md",
                      },
                      {
                        spaceId: "neighbor",
                        spacePath: neighbor,
                        path: "Diary.md",
                      },
                    ],
                  },
                }}
              />
            ) : (
              <ChangesControl
                origin={origin}
                target={{
                  ...scope,
                  kind: "page",
                  sourceShape: "directory",
                  path: "README.md",
                }}
              />
            )}
          </TooltipProvider>,
        );
      }),
    refresh: (spaces: string[] = [], raceActions = false) =>
      step(async () => {
        const notified = emitNativeTestEvent("runtime:refresh", {
          projectPath: project,
          spaces,
        });
        // The old keyboard listener and buttons still exist before React rerenders.
        if (raceActions) {
          shortcut(true);
          agent().click();
        }
        await notified;
      }),
    retry: () =>
      step(() => {
        const retry = body().querySelector<HTMLButtonElement>(
          '[role="alert"] button',
        )!;
        expect(retry.textContent).toBe(m.changes_retry());
        retry.click();
      }),
    assertNoEmptyClaim() {
      expect(body().textContent).not.toContain(m.changes_clean());
      expect(body().textContent).not.toContain(m.changes_filter_empty());
    },
    async assertBlocked() {
      expect(commit().disabled).toBe(true);
      expect(agent().disabled).toBe(true);
      await step(() => {
        commit().click();
        agent().click();
        shortcut(true);
      });
      expect(commands).toEqual([]);
    },
    async dispose() {
      await step(() => root.unmount());
      release();
      for (const path of answers.keys()) useGitStore.getState().clear(path);
      await setLocale(originalLocale, { reload: false });
      clearNativeMocks();
      restore();
      dom.window.close();
    },
  };
}

function createDom() {
  return new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost/" },
  );
}

function nextFrame(dom: JSDOM) {
  return new Promise<void>((resolve) => {
    dom.window.setTimeout(
      () => dom.window.requestAnimationFrame(() => resolve()),
      0,
    );
  });
}

async function selectChangeFilter(dom: JSDOM, label: string) {
  const doc = dom.window.document;
  await act(async () => {
    const trigger = doc.querySelector<HTMLElement>(
      '[data-changes-toolbar] [role="combobox"]',
    )!;
    trigger.focus();
    trigger.dispatchEvent(
      new dom.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }),
    );
    await nextFrame(dom);
  });
  const options = [...doc.querySelectorAll<HTMLElement>('[role="option"]')];
  const option = options.find((item) => item.textContent?.startsWith(label))!;
  assert.ok(option);
  assert.ok(option.querySelector("svg"));
  await act(async () => {
    option.click();
    await nextFrame(dom);
  });
}

function installDomGlobals(dom: JSDOM) {
  Object.defineProperty(dom.window.HTMLElement.prototype, "scrollIntoView", {
    configurable: true,
    value: () => undefined,
  });
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
    customElements: dom.window.customElements,
    CSSStyleSheet: class extends dom.window.CSSStyleSheet {
      replaceSync() {}
    },
    DOMRect: dom.window.DOMRect,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLButtonElement: dom.window.HTMLButtonElement,
    HTMLPreElement: dom.window.HTMLPreElement,
    HTMLStyleElement: dom.window.HTMLStyleElement,
    SVGElement: dom.window.SVGElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    PointerEvent: dom.window.MouseEvent,
    ResizeObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
    },
    document: dom.window.document,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    navigator: dom.window.navigator,
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    window: dom.window,
  };
  const previous = new Map<string, PropertyDescriptor | undefined>();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
  return () => {
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  };
}
