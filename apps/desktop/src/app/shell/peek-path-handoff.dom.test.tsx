import { expect, test } from "bun:test";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { Page } from "@/features/page";

if (process.env.SVODE_PEEK_PATH_HANDOFF_TEST !== "1") {
  test("Peek path handoff through the real Collection, Peek and Page detail", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PEEK_PATH_HANDOFF_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 60_000);
} else {
  const { mock } = bunTest;
  let convert: (path: string) => void = () => {};
  let mounts = 0;
  const record = () => {};
  const errors: unknown[] = [];
  mock.module("sonner", () => ({
    toast: Object.assign(record, {
      error: (message: unknown) => errors.push(message),
      info: record,
      success: record,
      warning: record,
      dismiss: () => {},
      get: () => undefined,
    }),
    Toaster: () => null,
  }));
  mock.module("@/features/editor", () => ({
    editorShortcuts: [],
    ControlledMarkdownEditor: () => null,
    PlateDocumentEditor: function Editor(props: {
      documentPath: string;
      initialPage: Page;
      onDocumentPathChange(path: string): void;
      registerPersistence(
        kind: "body",
        participant: {
          flush: () => Promise<void>;
          discard: () => Promise<void>;
        },
      ): () => void;
    }) {
      convert = props.onDocumentPathChange;
      const { registerPersistence } = props;
      useEffect(() => {
        mounts += 1;
        return registerPersistence("body", {
          flush: async () => {},
          discard: async () => {},
        });
      }, [registerPersistence]);
      return <textarea data-editor={props.documentPath} readOnly />;
    },
  }));

  const bootDom = new JSDOM("<!doctype html><div />", {
    pretendToBeVisual: true,
    url: "http://localhost/",
  });
  installDomGlobals(bootDom);
  const { ScopeSurfacePage } = await import("./scope-surface-page");
  const { CompactScopePeek } = await import("./compact-scope-peek");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const { createCollectionDirectoryOwner } =
    await import("@/features/scope-surfaces");
  const { emitNativeTestEvent: emit } =
    await import("@/platform/native/testing");

  const SPACE = "/space";
  const schema = {
    columns: [
      { name: "Note", type: "text" },
      { name: "Done", type: "boolean" },
      {
        name: "Owner",
        type: "relation",
        relation: "people",
        twoWay: "Tasks",
      },
    ],
    views: [{ name: "Table", type: "table" }],
  };
  const peopleSchema = {
    columns: [
      { name: "Tasks", type: "relation", relation: "tasks", twoWay: "Owner" },
    ],
    views: [{ name: "Table", type: "table" }],
  };

  // DF-130 fixture: `tasks` with a two-way `Owner` relation to `people`.
  function fixture(
    options: {
      handle?: (command: string, args: Record<string, unknown>) => unknown;
      facts?: (path: string) => unknown;
    } = {},
  ) {
    const files = new Map<string, ReturnType<typeof page>>([
      ["tasks/README.md", page("tasks/README.md", "tasks", {})],
      [
        "tasks/Item2.md",
        page("tasks/Item2.md", "Item2", {
          Note: "old",
          Done: true,
          Owner: "people/Ada.md",
        }),
      ],
      [
        "tasks/Item3.md",
        page("tasks/Item3.md", "Item3", { Note: "x", Done: false }),
      ],
      [
        "people/Ada.md",
        page("people/Ada.md", "Ada", { Tasks: ["tasks/Item2.md"] }),
      ],
    ]);
    mockNativeIpc(
      (command, rawArgs) => {
        const args = (rawArgs ?? {}) as Record<string, unknown>;
        const handled = options.handle?.(command, args);
        if (handled !== undefined) return handled;
        switch (command) {
          case "repository_access_get":
            return {
              status: "local",
              repositoryId: SPACE,
              generation: 1,
              checkedAt: null,
              expiresAt: null,
              reason: null,
              lastKnownStatus: null,
            };
          case "read_page": {
            const file = files.get(String(args.path));
            if (!file) throw `File not found: ${String(args.path)}`;
            return file;
          }
          case "get_page_schema": {
            const path = String(args.filePath ?? args.path ?? "");
            return path.startsWith("tasks/") && path !== "tasks/README.md"
              ? { schema, collectionRootPath: "tasks" }
              : null;
          }
          case "get_collection_schema":
            return args.collectionPath === "people" ? peopleSchema : schema;
          case "get_scope_owner_facts": {
            const path = String(args.path);
            const facts = options.facts?.(path);
            if (facts) return facts;
            if (!files.has(path)) throw `File not found: ${path}`;
            return {
              identity: "pageFile",
              ownerPath: path,
              contentPath: path,
              hasApp: false,
            };
          }
          case "query_collection_items":
            return [...files.values()].filter(
              (file) =>
                file.path.startsWith(`${String(args.collectionPath)}/`) &&
                !file.path.endsWith("README.md"),
            );
          case "list_collections":
            return [
              { path: "tasks", title: "tasks", nested: false },
              { path: "people", title: "people", nested: false },
            ];
          case "update_page_field": {
            // Title save renames the file and rewrites the reverse relation.
            const from = String(args.filePath);
            const current = files.get(from)!;
            const title = String(args.value);
            const to = `tasks/${title}.md`;
            const next = {
              ...current,
              path: to,
              meta: { ...current.meta, title },
            };
            files.delete(from);
            files.set(to, next);
            const ada = files.get("people/Ada.md")!;
            files.set("people/Ada.md", {
              ...ada,
              meta: { ...ada.meta, extra: { Tasks: [to] } },
            });
            return next;
          }
          case "get_page_detail_state":
            return { form: "leaf", subpageCount: 0, otherFileCount: 0 };
          case "resolve_relations_batch":
            return (args.values as string[]).map((value) => {
              const file = files.get(value);
              return file
                ? {
                    title: file.meta.title,
                    filePath: file.path,
                    collectionRootPath: file.path.split("/")[0],
                  }
                : null;
            });
          case "git_status":
            return { files: [], branch: "main" };
          case "navigation_expanded_paths":
            return [];
          case "list_templates":
            return [];
          default:
            return null;
        }
      },
      { shouldMockEvents: true },
    );
    return files;
  }

  function render(dom: JSDOM, children: ReactNode) {
    const root = createRoot(dom.window.document.getElementById("app")!);
    root.render(withProviders(children));
    return root;
  }

  function withProviders(children: ReactNode) {
    return (
      <ThemeProvider theme="light" setTheme={() => {}}>
        <TooltipProvider>{children}</TooltipProvider>
      </ThemeProvider>
    );
  }

  function captureErrors() {
    const errors: unknown[][] = [];
    const original = console.error;
    console.error = (...args: unknown[]) => {
      errors.push(args);
    };
    return {
      errors,
      failure: () =>
        errors.find(
          (entry) =>
            entry[0] === "Scope surface render failed" ||
            String(entry[0]).includes("Maximum update depth"),
        ),
      restore: () => {
        console.error = original;
      },
    };
  }

  function titleProps(title: HTMLInputElement) {
    return (
      title as unknown as Record<
        string,
        { onChange(event: unknown): void; onBlur(): void }
      >
    )[Object.keys(title).find((key) => key.startsWith("__reactProps"))!]!;
  }

  for (const timing of ["before rename", "while awaiting personal settings"]) {
    test(`a server title rename keeps the first item composer focused when clicked ${timing}`, async () => {
      await checkComposer(timing);
    });
  }

  async function checkComposer(timing: string) {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const { ActiveSpaceContent } = await import("./active-space-content");
    const { getSpaceSnapshot } = await import("@/features/space");
    const { SpaceFileWatcher } = await import("@/features/space/app-shell");
    const { getActiveContentPath, openScopeOwner, closeActiveContent } =
      await import("@/features/artifact");
    const save = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    const overlay = Promise.withResolvers<void>();
    const sort = [{ field: "created", desc: true }];
    const queries: unknown[] = [];
    const report = async (from: string, to: string) => {
      await emit("content:relocation", { space: SPACE, phase: "started" });
      started.resolve();
      await save.promise;
      await emit("content:relocation", {
        space: SPACE,
        phase: "finished",
        relocations: [{ from, to, converted: false }],
      });
      files.delete(from);
      const next = page(to, "Project", {});
      files.set(to, next);
      return next;
    };
    const files = fixture({
      facts: (path) => ({
        identity: "collectionDirectory",
        ownerPath: path.split("/")[0],
        contentPath: path,
        hasApp: false,
      }),
      handle: (command, args) => {
        switch (command) {
          case "open_project":
            return {
              kind: "opened",
              config: { name: "Root", icon: "" },
              project: {
                id: "root",
                path: SPACE,
                status: "ready",
                name: "Root",
              },
            };
          case "list_projects":
          case "list_spaces":
          case "list_tree_children":
            return [];
          case "update_page_field":
            return report(
              String(args.filePath),
              String(args.value) + "/README.md",
            );
          case "personal_view_read":
            return args.collectionPath === "Project"
              ? overlay.promise.then(() => ({
                  owner: "participant",
                  state: { sort },
                }))
              : {
                  owner: "participant",
                  state: { sort: [{ field: "updated", desc: false }] },
                };
          case "query_collection_items":
            if (args.collectionPath === "Project") queries.push(args.sort);
            return [];
        }
      },
    });
    files.set("Other/README.md", page("Other/README.md", "Other", {}));
    await getSpaceSnapshot().openRoot("root");
    openScopeOwner({
      kind: "collection",
      path: "tasks/README.md",
      spaceId: "root",
    });

    let root: ReturnType<typeof createRoot> | null = null;
    const doc = dom.window.document;
    try {
      await act(async () => {
        root = render(
          dom,
          <>
            <SpaceFileWatcher />
            <ActiveSpaceContent />
          </>,
        );
        await settle();
      });

      const title = Array.from(
        doc.querySelectorAll<HTMLInputElement>('input[type="text"]'),
      ).find((el) => el.value === "tasks")!;

      await act(async () => {
        title.focus();
        titleProps(title).onChange({ target: { value: "Project" } });
      });
      await act(async () => {
        titleProps(title).onBlur();
        await started.promise;
      });

      const button = Array.from(doc.querySelectorAll("button")).find((el) =>
        el.textContent?.includes("Create first item"),
      )!;
      const rename = async () => {
        await act(async () => {
          save.resolve();
          await settle();
        });
        expect(getActiveContentPath()).toBe("Project/README.md");
        expect(queries).toEqual([]);
      };
      if (timing === "while awaiting personal settings") await rename();
      expect(button.isConnected).toBe(true);
      await act(async () => {
        button.click();
      });
      const input = doc.querySelector<HTMLInputElement>("tfoot input")!;
      expect(Boolean(input)).toBe(true);
      await act(async () => {
        titleProps(input).onChange({ target: { value: "draft" } });
      });
      if (timing === "before rename") await rename();
      expect(doc.querySelectorAll("tfoot input")).toHaveLength(1);
      expect(input === doc.activeElement).toBe(true);
      await act(async () => {
        overlay.resolve();
        await settle();
      });
      expect(queries).toEqual([sort]);
      expect(input === doc.querySelector("tfoot input")).toBe(true);
      expect(doc.querySelector("tfoot input") === doc.activeElement).toBe(true);
      expect(input.value).toBe("draft");
      await act(async () => {
        openScopeOwner({
          kind: "collection",
          path: "Other/README.md",
          spaceId: "root",
        });
        await settle();
      });
      expect(getActiveContentPath()).toBe("Other/README.md");
      expect(doc.querySelector("tfoot input")).toBeNull();
      expect(doc.body.textContent).toContain("Create first item");
    } finally {
      save.resolve();
      overlay.resolve();
      await act(async () => root?.unmount());
      closeActiveContent();
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }

  test("watcher refresh retires at title publication before the collection owner changes", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const { CollectionViewsSurface } =
      await import("@/features/collection/scope-surface");
    const { publishPageTitleOutcome } =
      await import("@/features/page/navigation");
    const queries: string[] = [];
    const late = Promise.withResolvers<never>();
    const from = "Untitled/README.md";
    const to = "Project/README.md";
    const moved = { ...page(to, "Project", {}), warnings: [] };
    fixture({
      handle(command, args) {
        if (command !== "query_collection_items") return;
        queries.push(String(args.collectionPath));
        if (args.collectionPath === "Project")
          throw new Error("active read failed");
        return queries.length === 2 ? late.promise : [];
      },
    });
    const surface = (path: string) => (
      <CollectionViewsSurface
        spaceId="root"
        spacePath={SPACE}
        projectPath={SPACE}
        pagePath={path}
        renderPeek={() => null}
      />
    );
    let root: ReturnType<typeof createRoot> | null = null;
    const schedule = async () => {
      // Drive the existing watcher debounce before allowing the owner to render.
      const timers: Window = window;
      const original = timers.setTimeout;
      let flush: (() => void) | undefined;
      try {
        timers.setTimeout = (callback, delay, ...args) => {
          if (delay !== 75 || typeof callback !== "function")
            return original(callback, delay, ...args);
          flush = () => callback();
          return -1;
        };
        await act(async () => {
          await emit("file:changed", { path: from, space: SPACE });
          await emit("file:deleted", { path: "Untitled", space: SPACE });
        });
        expect(flush).toBeDefined();
        return flush!;
      } finally {
        timers.setTimeout = original;
      }
    };
    try {
      await act(async () => {
        root = render(dom, surface(from));
      });
      expect(queries).toEqual(["Untitled"]);
      errors.length = 0;
      await act(async () => {
        publishPageTitleOutcome("/other", from, moved);
        publishPageTitleOutcome(SPACE, "Other/README.md", moved);
      });
      const external = await schedule();
      await act(async () => external());
      expect(queries).toEqual(["Untitled", "Untitled"]);
      const stale = await schedule();
      await act(async () => publishPageTitleOutcome(SPACE, from, moved));
      await act(async () => stale());
      expect(queries).toEqual(["Untitled", "Untitled"]);
      await act(async () => late.reject(new Error("old read failed")));
      expect(errors).toEqual([]);
      await act(async () => root?.render(withProviders(surface(to))));
      expect(queries).toEqual(["Untitled", "Untitled", "Project"]);
      expect(errors).toEqual(["Could not load table."]);
      // Reusing the old name is a new source, not a retired watcher.
      await act(async () => root?.render(withProviders(surface(from))));
      expect(queries).toEqual(["Untitled", "Untitled", "Project", "Untitled"]);
      expect(errors).toHaveLength(1);
    } finally {
      await act(async () => root?.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("E130-1: rename title from Peek keeps the parent Collection and the Peek on the new path", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const reported = captureErrors();
    fixture();
    const owner = createCollectionDirectoryOwner({
      status: "ready",
      spaceId: "space-1",
      spacePath: SPACE,
      projectPath: SPACE,
      ownerPath: "tasks",
      hasSchema: true,
      hasApp: false,
    } as never);
    let root: ReturnType<typeof createRoot> | null = null;
    const text = () => dom.window.document.body.textContent ?? "";
    try {
      await act(async () => {
        root = render(
          dom,
          <ScopeSurfacePage
            owner={owner}
            presentation="full"
            openIntent={{ kind: "target", surfaceId: "pages" }}
            openRequestKey={1}
          />,
        );
        await settle(20);
      });
      const row = Array.from(
        dom.window.document.querySelectorAll<HTMLElement>("tr"),
      ).find((item) => item.textContent?.includes("Item2"))!;
      await act(async () => {
        row.dispatchEvent(
          new dom.window.MouseEvent("dblclick", { bubbles: true, button: 0 }),
        );
        await settle(20);
      });
      const title = Array.from(
        dom.window.document.querySelectorAll<HTMLInputElement>(
          'input[type="text"]',
        ),
      ).find((input) => input.value === "Item2")!;
      expect(Boolean(title)).toBe(true);
      // Portal events do not reach React under this JSDOM setup; drive the
      // title field through its React handlers (TitleZone commits on blur).
      await act(async () => {
        title.focus();
        titleProps(title).onChange({ target: { value: "Item234" } });
      });
      await act(async () => {
        titleProps(title).onBlur();
        await settle(20);
      });
      await act(async () => {
        for (const path of [
          "tasks/Item2.md",
          "tasks/Item234.md",
          "people/Ada.md",
        ])
          await emit("file:changed", { path, space: SPACE });
        await new Promise((resolve) => setTimeout(resolve, 200));
        await settle(20);
      });

      expect(reported.failure()).toBe(undefined);
      expect(text().includes("Unable to display this section")).toBe(false);
      const inputs = Array.from(
        dom.window.document.querySelectorAll<HTMLInputElement>(
          'input[type="text"]',
        ),
      ).map((input) => input.value);
      expect(inputs.includes("Item234")).toBe(true);
      expect(
        dom.window.document.querySelector(
          'textarea[data-editor="tasks/Item234.md"]',
        ) === null,
      ).toBe(false);
      expect(
        Array.from(dom.window.document.querySelectorAll("tr")).some((item) =>
          item.textContent?.includes("Item234"),
        ),
      ).toBe(true);
    } finally {
      reported.restore();
      await act(async () => root?.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }, 30_000);

  test("a converted Collection Peek keeps the first draft while its new title and owner settle", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const original = "tasks/Before.md";
    const before = "tasks/Before";
    const after = "tasks/After";
    const from = `${before}/README.md`;
    const to = `${after}/README.md`;
    const renamed = page(to, "After", {});
    const old = page(from, "Before", {});
    const saveStarted = Promise.withResolvers<void>();
    const finishSave = Promise.withResolvers<void>();
    const finishFacts = Promise.withResolvers<void>();
    const lateReadStarted = Promise.withResolvers<void>();
    const finishLateRead = Promise.withResolvers<typeof schema>();
    let originalReads = 0;
    let destinationRequested = false;
    let holdLateRead = false;
    const collectionFacts = (path: string) => ({
      identity: "collectionDirectory",
      ownerPath: path === from ? before : after,
      contentPath: path,
      hasApp: false,
    });
    const files = fixture({
      facts(path) {
        if (path === from) return collectionFacts(path);
        if (path !== to) return null;
        destinationRequested = true;
        return finishFacts.promise.then(() => collectionFacts(path));
      },
      handle(command, args) {
        if (command === "update_page_field" && args.field === "title") {
          expect(args.filePath).toBe(from);
          expect(args.value).toBe("After");
          saveStarted.resolve();
          return finishSave.promise.then(() => {
            files.delete(from);
            files.set(to, renamed);
            return renamed;
          });
        }
        if (command === "query_collection_items") return [];
        if (
          command === "get_collection_schema" &&
          args.collectionPath === before
        )
          originalReads++;
        if (
          command === "get_collection_schema" &&
          args.collectionPath === after &&
          holdLateRead
        ) {
          lateReadStarted.resolve();
          return finishLateRead.promise;
        }
        if (command === "personal_view_read") return { owner: "client" };
      },
    });
    files.set(original, page(original, "Before", {}));
    const doc = dom.window.document;
    let root: ReturnType<typeof createRoot> | null = null;
    try {
      await act(async () => {
        root = render(
          dom,
          <CompactScopePeek
            path={original}
            spaceId="space-1"
            spacePath={SPACE}
            projectPath={SPACE}
            sessionKey="converted-peek"
            onExpand={() => {}}
            onClose={() => {}}
            registerNavigationGuard={() => () => {}}
            dismiss={() => {}}
          />,
        );
        await settle(20);
      });
      const peek = doc.getElementById("app")!;
      expect(
        peek.querySelector(`textarea[data-editor="${original}"]`),
      ).not.toBeNull();
      files.delete(original);
      files.set(from, old);
      await act(async () => {
        convert(from);
        await settle(30);
      });
      const title = Array.from(
        peek.querySelectorAll<HTMLInputElement>('input[type="text"]'),
      ).find((input) => input.value === "Before")!;
      const pages = Array.from(peek.querySelectorAll("button")).find(
        (button) => button.textContent === "Pages",
      )!;
      await act(async () => {
        pages.dispatchEvent(
          new dom.window.MouseEvent("mousedown", { bubbles: true, button: 0 }),
        );
        await settle(30);
      });
      const firstItem = Array.from(peek.querySelectorAll("button")).find(
        (button) => button.textContent?.includes("Create first item"),
      )!;
      await act(async () => {
        title.focus();
        titleProps(title).onChange({ target: { value: "After" } });
      });
      await act(async () => {
        titleProps(title).onBlur();
        await saveStarted.promise;
      });
      await act(async () => firstItem.click());
      const input = peek.querySelector<HTMLInputElement>("tfoot input")!;
      expect(input === doc.activeElement).toBe(true);
      await act(async () =>
        titleProps(input).onChange({ target: { value: "Draft item" } }),
      );
      const expectDraft = () => {
        expect(peek.querySelector("tfoot input") === input).toBe(true);
        expect(doc.activeElement === input).toBe(true);
        expect(input.value).toBe("Draft item");
      };
      expectDraft();
      await act(async () => {
        finishSave.resolve();
        await settle(20);
      });
      expect(destinationRequested).toBe(true);
      expectDraft();
      expect(originalReads).toBe(1);
      await act(async () => {
        finishFacts.resolve();
        await settle(20);
      });
      expectDraft();

      // Deliver the normal file notifications only after the Peek adopted
      // the new path. Keep the resulting schema read pending across a commit.
      holdLateRead = true;
      await act(async () => {
        await emit("file:changed", { path: to, space: SPACE });
        await emit("file:changed", {
          path: `${after}/schema.yaml`,
          space: SPACE,
        });
        await lateReadStarted.promise;
      });
      expectDraft();
      await act(async () => {
        finishLateRead.resolve(schema);
        await settle(20);
      });
      expectDraft();
    } finally {
      finishSave.resolve();
      finishFacts.resolve();
      finishLateRead.resolve(schema);
      await act(async () => root?.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }, 30_000);

  test("a conversion inside a Peek hands its new path to the host once while the owner of that path is unresolved", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const reported = captureErrors();
    let resolveFacts: (facts: unknown) => void = () => {};
    const unresolvedFacts = new Promise((resolve) => {
      resolveFacts = resolve;
    });
    const files = fixture({
      facts: (path) =>
        path === "tasks/Item2/README.md" ? unresolvedFacts : null,
    });
    const published: string[] = [];
    let root: ReturnType<typeof createRoot> | null = null;
    mounts = 0;
    try {
      await act(async () => {
        root = render(
          dom,
          <CompactScopePeek
            path="tasks/Item2.md"
            spaceId="space-1"
            spacePath={SPACE}
            projectPath={SPACE}
            sessionKey="peek-1"
            onExpand={() => {}}
            onClose={() => {}}
            registerNavigationGuard={() => () => {}}
            onContentPathChange={(path) => published.push(path)}
            dismiss={() => {}}
          />,
        );
        await settle(20);
      });
      expect(
        dom.window.document.querySelector(
          'textarea[data-editor="tasks/Item2.md"]',
        ) === null,
      ).toBe(false);
      const converted = {
        ...files.get("tasks/Item2.md")!,
        path: "tasks/Item2/README.md",
      };
      files.delete("tasks/Item2.md");
      files.set(converted.path, converted);
      await act(async () => {
        convert("tasks/Item2/README.md");
        await settle(20);
      });
      expect(reported.failure()).toBe(undefined);
      expect(published).toEqual(["tasks/Item2/README.md"]);

      await act(async () => {
        resolveFacts({
          identity: "pageDirectory",
          ownerPath: "tasks/Item2",
          contentPath: "tasks/Item2/README.md",
          hasApp: false,
        });
        await settle(20);
      });
      expect(reported.failure()).toBe(undefined);
      expect(published).toEqual(["tasks/Item2/README.md"]);
      expect(
        dom.window.document.querySelector(
          'textarea[data-editor="tasks/Item2/README.md"]',
        ) === null,
      ).toBe(false);
      expect(mounts).toBe(1);
    } finally {
      reported.restore();
      await act(async () => root?.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }, 30_000);
}

function page(path: string, title: string, extra: Record<string, unknown>) {
  return {
    path,
    body: "",
    meta: {
      title,
      icon: null,
      created: "2026-09-20T00:00:00Z",
      updated: "2026-09-20T00:00:00Z",
      extra,
    },
    source_version: "v1",
  };
}

async function settle(rounds = 5) {
  for (let i = 0; i < rounds; i += 1)
    await new Promise((resolve) => setTimeout(resolve, 0));
}

function installDomGlobals(dom: JSDOM) {
  Object.defineProperties(dom.window.HTMLElement.prototype, {
    attachEvent: {
      configurable: true,
      value(this: HTMLElement, name: string, listener: EventListener) {
        this.addEventListener(name.replace(/^on/, ""), listener);
      },
    },
    detachEvent: {
      configurable: true,
      value(this: HTMLElement, name: string, listener: EventListener) {
        this.removeEventListener(name.replace(/^on/, ""), listener);
      },
    },
  });
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CustomEvent: dom.window.CustomEvent,
    DOMRect: dom.window.DOMRect,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    HTMLTextAreaElement: dom.window.HTMLTextAreaElement,
    SVGElement: dom.window.SVGElement,
    PointerEvent: dom.window.MouseEvent,
    ResizeObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
    },
    IntersectionObserver: class {
      disconnect() {}
      observe() {}
      unobserve() {}
      takeRecords() {
        return [];
      }
    },
    document: dom.window.document,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    localStorage: dom.window.localStorage,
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
