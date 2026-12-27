import { expect, test } from "bun:test";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect, useState, useMemo, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { Page } from "@/features/page";
import type { SpaceInfo } from "@/features/space";

if (process.env.SVODE_COMPACT_SCOPE_TEST !== "1") {
  test("Compact Page integration through both real Sheet adapters", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_COMPACT_SCOPE_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const { mock } = bunTest;
  let mounts = 0;
  let _unmounts = 0;
  let flushBody: () => Promise<void> = async () => {};
  let discardBody: () => Promise<void> = async () => {};
  // The body holds unsaved work, which a drop gives up.
  let bodyWork = false;
  let _convert: (path: string) => void = () => {};
  const appBroken = false;
  let headerBroken = false;
  const lifecycle: string[] = [];
  let htmlDocumentApp: unknown = null;
  const toasts: string[] = [];
  const record = (message: unknown) => {
    toasts.push(String(message));
  };
  mock.module("sonner", () => ({
    toast: Object.assign(record, {
      error: record,
      info: record,
      success: record,
      warning: record,
      dismiss: () => {},
      get: () => undefined,
    }),
    Toaster: () => null,
  }));
  mock.module("@/features/editor", () => ({
    PlateDocumentEditor: function Editor(props: {
      documentPath: string;
      initialPage: Page;
      readOnly: boolean;
      registerPersistence(
        kind: "body",
        participant: {
          flush: () => Promise<void>;
          discard: () => Promise<void>;
          hasWork: () => boolean;
          drop: () => void;
        },
      ): () => void;
      onDocumentPathChange(path: string): void;
    }) {
      _convert = props.onDocumentPathChange;
      const { registerPersistence } = props;
      useEffect(() => {
        mounts += 1;
        const unregister = registerPersistence("body", {
          flush: () => flushBody(),
          discard: () => discardBody(),
          hasWork: () => bodyWork,
          drop: () => {
            bodyWork = false;
          },
        });
        return () => {
          _unmounts += 1;
          unregister();
        };
      }, [registerPersistence]);
      return (
        <textarea
          data-editor={props.documentPath}
          defaultValue={props.initialPage.body}
          readOnly={props.readOnly}
        />
      );
    },
  }));
  mock.module("@/features/document", () => ({
    probeDocumentTarget: () => ({ status: "no_match" }),
    htmlDocumentApp: async () => htmlDocumentApp,
    isHtmlDocumentPath: (path: string) => /\.html?$/i.test(path),
    documentFormatFromPath: () => null,
    documentHasInlinePreview: () => false,
    localHtmlDocumentFile: () => null,
  }));
  mock.module("@/features/media", () => ({
    heldSvgSnapshot: () => { throw new Error("Unexpected diagram in Compact Page"); },
    formatMediaBytes: (value: number) => `${value} B`,
    formatMediaDuration: (value: number) => String(value),
    mediaFamilyFromFormat: () => null,
    mediaFormatFromPath: () => null,
    probeMediaTarget: () => ({ status: "no_match" }),
    useAssetSourceUrl: () => undefined,
    useAssetSource: () => ({}),
    mediaFailureTitle: () => "",
    mediaFailureDescription: () => "",
  }));
  mock.module("@/features/page/ui/page-property-panel", () => ({
    PagePropertyPanel: () => null,
  }));
  mock.module("@/features/properties/panel", () => ({
    CollectionPropertyPanel: () => null,
  }));
  mock.module("@/features/page/ui/page-identity-header", () => ({
    PageIdentityHeader: ({
      title,
      actions,
      readOnly,
    }: {
      title: string;
      actions: ReactNode;
      readOnly: boolean;
    }) => {
      if (headerBroken) throw new Error("Peek header failed");
      return (
        <header data-read-only={readOnly}>
          {title}
          {actions}
        </header>
      );
    },
    PageIdentityHeaderSkeleton: () => <header>Loading</header>,
  }));
  mock.module("@/features/page/ui/page-detail-actions", () => ({
    PageDetailActions: () => null,
  }));
  mock.module("@/features/page/ui/page-system-fields", () => ({
    PageSystemFields: () => null,
  }));
  mock.module("@/features/content-actions/ui/content-delete-dialog", () => ({
    ContentDeleteDialog: () => null,
  }));
  mock.module("./app-with-variables", () => ({
    AppWithVariables: function App({
      owner,
    }: {
      owner: { ownerPath: string };
    }) {
      useEffect(() => {
        lifecycle.push("mount:app");
        return () => {
          lifecycle.push("unmount:app");
        };
      }, []);
      if (appBroken) throw new Error("App viewport failed");
      return <div data-app={owner.ownerPath} />;
    },
  }));
  mock.module("@/features/attachments/ui/attachments-surface", () => ({
    AttachmentsSurface: ({
      owner,
      readOnly,
    }: {
      owner: { contentPath: string; hasDirectCollection: boolean };
      readOnly: boolean;
    }) => (
      <div
        data-attachments={owner.contentPath}
        data-collection={owner.hasDirectCollection}
        data-read-only={readOnly}
      />
    ),
  }));
  mock.module("@/features/collection/scope-surface", () => ({
    CollectionViewsSurface: () => <div data-collection-view />,
  }));
  mock.module("@/features/routines", () => ({
    RoutinesSurface: () => <div data-routines />,
  }));
  const bootDom = new JSDOM("<!doctype html><div />", {
    pretendToBeVisual: true,
    url: "http://localhost/",
  });
  installDomGlobals(bootDom);
  const { CompactScopePeek } = await import("./compact-scope-peek");
  const { PagePeekSheet } = await import("@/features/collection/app-shell");
  const { AttachmentsPeek } = await import("@/features/attachments");
  const { AttachmentOwnerPeek } = await import("./attachment-owner-peek");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { SidebarProvider } = await import("@/components/ui/sidebar");
  const { getActiveContentSelection, closeActiveContent } =
    await import("@/features/artifact");
  const { openPage } = await import("@/features/page/navigation");
  const { ScopeSurfaceErrorBoundary } =
    await import("@/features/scope-surfaces");
  const m = await import("@/paraglide/messages.js");
  test("Page+App+Attachments keeps one writer and selected Expand through Collection/relation/template and Attachments", async () => {
    for (const family of ["collection", "attachments"] as const) {
      const dom = new JSDOM("<!doctype html><div id=app></div>", {
        pretendToBeVisual: true,
        url: "http://localhost/?view=Original",
      });
      const restore = installDomGlobals(dom);
      mounts = 0;
      _unmounts = 0;
      let blocked = true;
      let hasApp = true;
      let ownerFactReads = 0;
      flushBody = async () => {
        if (blocked) throw new Error("save blocked");
      };
      const page: Page = {
        path: "Notes/README.md",
        body: "draft",
        meta: {
          title: "Notes",
          icon: null,
          created: "",
          updated: "",
          extra: {},
        },
      };
      mockNativeIpc(
        (command, args) => {
          if (command === "repository_access_get")
            return {
              status: "local",
              repositoryId: "/target",
              generation: 1,
              checkedAt: null,
              expiresAt: null,
              reason: null,
              lastKnownStatus: null,
            };
          if (command === "read_page") return page;
          if (command === "get_page_schema") return null;
          if (command === "get_scope_owner_facts") {
            ownerFactReads += 1;
            return {
              identity: "pageDirectory",
              ownerPath: "Notes",
              contentPath: String(args && "path" in args ? args.path : ""),
              hasApp,
            };
          }
          throw new Error(`Unexpected IPC: ${command}`);
        },
        { shouldMockEvents: true },
      );
      closeActiveContent();
      const root = createRoot(dom.window.document.getElementById("app")!);
      const owner = {
        ownerKey: "space:origin",
        identityKind: "registered-space" as const,
        projectPath: "/project",
        spacePath: "/origin",
        spaceId: "origin",
        ownerPath: ".",
        contentPath: "README.md",
        hasDirectCollection: false,
      };
      function Harness() {
        const [open, setOpen] = useState(true);
        return (
          <TooltipProvider>
            {family === "collection" ? (
              <PagePeekSheet
                target={
                  open
                    ? {
                        page,
                        nested: false,
                        spaceId: "target",
                        spacePath: "/target",
                        template: {
                          slug: "notes",
                          collectionPath: "Tasks",
                          isDefault: false,
                        },
                      }
                    : null
                }
                readOnly={true}
                spacePath="/origin"
                spaceId="origin"
                projectPath="/project"
                onOpenChange={setOpen}
                onOpenPath={() => {}}
                onDuplicatePage={() => {}}
                onDeletePage={() => {}}
                onConvertedPage={() => {}}
                renderPeek={(context) => (
                  <CompactScopePeek key={context.sessionKey} {...context} />
                )}
              />
            ) : (
              <AttachmentsPeek
                owner={owner}
                readOnly={true}
                target={
                  open
                    ? {
                        item: {
                          key: "page:Notes",
                          path: page.path,
                          contentPath: page.path,
                          ownerPath: "Notes",
                          sourcePath: page.path,
                          sourceShape: "directory",
                          kind: "page",
                          hasApp: true,
                          icon: null,
                          displayName: "Notes item",
                          modified: "",
                          sizeBytes: null,
                          format: "",
                          availability: "available",
                        },
                        owner: {
                          projectPath: "/project",
                          spacePath: "/target",
                          spaceId: "target",
                          ownerPath: ".",
                          repositoryPath: "/target",
                        },
                        mode: "peek",
                        sourceGeneration: "one",
                        activation: { itemId: "page:Notes" },
                      }
                    : null
                }
                onOpenChange={setOpen}
                renderOwnerPeek={(context) => (
                  <AttachmentOwnerPeek {...context} />
                )}
              />
            )}
          </TooltipProvider>
        );
      }
      const previousError = console.error;
      console.error = previousError;
      try {
        await act(async () => {
          root.render(<Harness />);
          await settle();
        });
        expect(tabs(dom).map((tab) => tab.textContent)).toEqual([
          "Readme",
          "App",
          "Attachments",
        ]);
        // P1 and P3: the Page title on the left, then Changes, Expand, ×.
        const bar = topBar(dom);
        expect(identityName(dom)).toBe("Notes");
        const order = [
          bar.querySelector("[data-peek-identity]"),
          bar.querySelector("[data-changes-trigger]"),
          bar.querySelector(`[aria-label="${m.peek_expand()}"]`),
          bar.querySelector(`[aria-label="${m.peek_close()}"]`),
        ].filter((element) => element !== null);
        expect(order.length).toBe(4);
        expect(
          bar
            .querySelector("[data-changes-trigger]")
            ?.getAttribute("aria-label")
            ?.includes("Notes"),
        ).toBe(true);
        for (let index = 1; index < order.length; index += 1)
          expect(precedes(order[index - 1]!, order[index]!)).toBe(true);
        expect(
          dom.window.document
            .querySelector('[data-slot="sheet-content"]')
            ?.textContent?.includes("Full page"),
        ).toBe(false);
        const { emitNativeTestEvent: emit } =
          await import("@/platform/native/testing");
        const fileEvent = async (name: string, path: string) =>
          act(async () => {
            await emit(name, { space: "/target", path });
            await settle();
          });
        const reads = ownerFactReads;
        await fileEvent("file:changed", "Notes/Other.md");
        await fileEvent("file:created", "Notes/Sub/app.yaml");
        expect(ownerFactReads).toBe(reads);
        hasApp = false;
        await fileEvent("file:deleted", "Notes/app.yaml");
        expect(tabs(dom).map((tab) => tab.textContent)).toEqual([
          "Readme",
          "Attachments",
        ]);
        hasApp = true;
        await fileEvent("file:created", "Notes/app.yaml");
        expect(tabs(dom).map((tab) => tab.textContent)).toEqual([
          "Readme",
          "App",
          "Attachments",
        ]);
        expect(mounts).toBe(1);
        const editor = dom.window.document.querySelector("textarea")!;
        expect(editor.readOnly).toBe(false);
        editor.value = "unsaved draft";
        editor.setSelectionRange(2, 5);
        await clickTab(dom, 1);
        expect(dom.window.document.querySelector("[data-app]")).toBeNull();
        blocked = false;
        await clickTab(dom, 1);
        expect(Boolean(dom.window.document.querySelector("[data-app]"))).toBe(
          true,
        );
        expect(Boolean(editor.closest("[hidden]"))).toBe(true);
        await clickTab(dom, 0);
        expect(dom.window.document.querySelector("textarea")).toBe(editor);
        expect(editor.value).toBe("unsaved draft");
        expect(editor.selectionStart).toBe(2);
        expect(mounts).toBe(1);
        await clickTab(dom, 2);
        expect(dom.window.location.search).toBe("?view=Original");
        const full = dom.window.document.querySelector<HTMLButtonElement>(
          `[data-peek-top-bar] [aria-label="${m.peek_expand()}"]`,
        )!;
        await act(async () => {
          full.click();
          await settle();
        });
        const selected = getActiveContentSelection().selection;
        expect(selected?.kind).toBe("artifact");
        if (selected?.kind === "artifact") {
          expect(selected.request.intent.target.spaceId).toBe("target");
          expect(selected.request.intent.scopeOpenIntent).toEqual({
            kind: "target",
            surfaceId: "attachments",
          });
        }
      } finally {
        await act(async () => root.unmount());
        closeActiveContent();
        clearNativeMocks();
        console.error = previousError;
        restore();
        dom.window.close();
      }
    }
  }, 30000);
  test("render error inside Peek stays in its Sheet, is reported and the Peek can be closed", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const page: Page = {
      path: "Tasks/Item2.md",
      body: "",
      meta: { title: "Item2", icon: null, created: "", updated: "", extra: {} },
    };
    mockNativeIpc(
      (command, args) => {
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "/space",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: null,
            lastKnownStatus: null,
          };
        if (command === "read_page") return page;
        if (command === "get_page_schema") return null;
        if (command === "get_scope_owner_facts") {
          const path = String(args && "path" in args ? args.path : "");
          return {
            identity: "pageFile",
            ownerPath: path,
            contentPath: path,
            hasApp: false,
          };
        }
        throw new Error(`Unexpected IPC: ${command}`);
      },
      { shouldMockEvents: true },
    );
    const root = createRoot(dom.window.document.getElementById("app")!);
    function Harness() {
      const [open, setOpen] = useState(true);
      return (
        <TooltipProvider>
          <ScopeSurfaceErrorBoundary>
            <div data-parent-collection />
            <PagePeekSheet
              target={open ? { page, nested: false } : null}
              readOnly={false}
              spacePath="/space"
              spaceId="space"
              projectPath="/space"
              onOpenChange={setOpen}
              onOpenPath={() => {}}
              onDuplicatePage={() => {}}
              onDeletePage={() => {}}
              onConvertedPage={() => {}}
              renderPeek={(context) => (
                <CompactScopePeek key={context.sessionKey} {...context} />
              )}
            />
          </ScopeSurfaceErrorBoundary>
        </TooltipProvider>
      );
    }
    const previousError = console.error;
    const reported: unknown[][] = [];
    console.error = (...args: unknown[]) => {
      reported.push(args);
    };
    headerBroken = true;
    try {
      await act(async () => {
        root.render(<Harness />);
        await settle();
      });
      const document = dom.window.document;
      expect(Boolean(document.querySelector("[data-parent-collection]"))).toBe(
        true,
      );
      const sheet = document.querySelector('[data-slot="sheet-content"]');
      expect(sheet?.textContent?.includes(m.scope_surface_render_error())).toBe(
        true,
      );
      const report = reported.find(
        ([message]) => message === "Scope surface render failed",
      );
      expect((report?.[1] as Error | undefined)?.message).toBe(
        "Peek header failed",
      );
      expect(String(report?.[2]).includes("PageIdentityHeader")).toBe(true);
      const close = sheet!.querySelector<HTMLButtonElement>(
        `[aria-label="${m.peek_close()}"]`,
      )!;
      await act(async () => {
        close.click();
        await settle();
      });
      expect(document.querySelector('[data-slot="sheet-content"]')).toBeNull();
      expect(Boolean(document.querySelector("[data-parent-collection]"))).toBe(
        true,
      );
    } finally {
      headerBroken = false;
      await act(async () => root.unmount());
      clearNativeMocks();
      console.error = previousError;
      restore();
      dom.window.close();
    }
  });
  test("a chat attachment Page peek shows the Page identity, Expand and × in the shared top bar", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const page: Page = {
      path: "Tasks/Item2.md",
      body: "",
      meta: {
        title: "Item2 title",
        icon: "🧭",
        created: "",
        updated: "",
        extra: {},
      },
    };
    mockNativeIpc(
      (command, args) => {
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "/target",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: null,
            lastKnownStatus: null,
          };
        if (command === "read_page") return page;
        if (command === "get_page_schema") return null;
        if (command === "get_scope_owner_facts") {
          const path = String(args && "path" in args ? args.path : "");
          return {
            identity: "pageFile",
            ownerPath: path,
            contentPath: path,
            hasApp: false,
          };
        }
        if (command === "git_status")
          return {
            branch: "main",
            ahead: 0,
            behind: 0,
            hasStaged: false,
            hasUnstaged: true,
            hasConflicts: false,
            tracking: null,
            files: ["Tasks/Item2.md", "Tasks/Item3.md"].map((path) => ({
              path,
              state: "modified",
            })),
          };
        throw new Error(`Unexpected IPC: ${command}`);
      },
      { shouldMockEvents: true },
    );
    const { registerRootSpace } = await import("@/features/space");
    const { ChatAttachmentOpenerContext } =
      await import("@/features/agent-sessions");
    const { ChatAttachmentPeekProvider } =
      await import("./chat-attachment-peek");
    const { useContext } = await import("react");
    registerRootSpace({
      id: "target",
      name: "Target",
      path: "/target",
    } as SpaceInfo);
    function Opener() {
      const open = useContext(ChatAttachmentOpenerContext);
      return (
        <button
          data-open-attachment
          onClick={() =>
            open?.({ path: "/target/Tasks/Item2.md", name: "Item2.md" })
          }
        />
      );
    }
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChatAttachmentPeekProvider>
              <Opener />
            </ChatAttachmentPeekProvider>
          </TooltipProvider>,
        );
        await settle();
      });
      await act(async () => {
        dom.window.document
          .querySelector<HTMLElement>("[data-open-attachment]")!
          .click();
        await settle();
      });
      const bar = topBar(dom);
      // The Page title, not the attachment's file name, and its icon.
      expect(identityName(dom)).toBe("Item2 title");
      expect(
        bar.querySelector("[data-peek-identity]")?.textContent?.includes("🧭"),
      ).toBe(true);
      const expand = bar.querySelector(`[aria-label="${m.peek_expand()}"]`)!;
      const close = bar.querySelector<HTMLButtonElement>(
        `[aria-label="${m.peek_close()}"]`,
      )!;
      expect(expand.textContent).toBe("");
      // P2: Changes of the Page file before Expand.
      const changes = bar.querySelector("[data-changes-trigger]")!;
      expect(changes.textContent).toBe("1");
      expect(changes.getAttribute("aria-label")?.includes("Item2 title")).toBe(
        true,
      );
      expect(
        precedes(bar.querySelector("[data-peek-identity]")!, changes),
      ).toBe(true);
      expect(precedes(changes, expand)).toBe(true);
      expect(precedes(expand, close)).toBe(true);
      // The Page header of this peek has no Pin button any more.
      expect(
        dom.window.document.querySelector(
          '[data-slot="sheet-content"] header button',
        ),
      ).toBeNull();
      await act(async () => {
        close.click();
        await settle();
      });
      expect(
        dom.window.document.querySelector('[data-slot="sheet-content"]'),
      ).toBeNull();
    } finally {
      await act(async () => root.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
  test("chat HTML of a Space that is itself an App opens the Peek of that Space on its App", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const ownerFacts: string[] = [];
    // The answer of `content_source_html_app_directory` for a Space that is an App.
    htmlDocumentApp = { kind: "space" };
    mockNativeIpc(
      (command, args) => {
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "/site",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: null,
            lastKnownStatus: null,
          };
        if (command === "get_scope_owner_facts") {
          ownerFacts.push(String(args && "path" in args ? args.path : ""));
          throw new Error("the Space root is a registered Space owner");
        }
        if (command === "read_page")
          return {
            path: "README.md",
            body: "",
            meta: {
              title: "Site home",
              icon: null,
              created: "",
              updated: "",
              extra: {},
            },
          };
        // Changes, schema and the like of the Space are not under test.
        return null;
      },
      { shouldMockEvents: true },
    );
    closeActiveContent();
    const { registerRootSpace } = await import("@/features/space");
    const { ChatAttachmentOpenerContext } =
      await import("@/features/agent-sessions");
    const { ChatAttachmentPeekProvider } =
      await import("./chat-attachment-peek");
    const { useContext } = await import("react");
    registerRootSpace({
      id: "site",
      name: "Site",
      icon: "",
      path: "/site",
      status: "ready",
      hasSchema: false,
      hasApp: true,
    } as SpaceInfo);
    function Opener() {
      const open = useContext(ChatAttachmentOpenerContext);
      return (
        <button
          data-open-attachment
          onClick={() =>
            open?.({ path: "/site/index.html", name: "index.html" })
          }
        />
      );
    }
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <ChatAttachmentPeekProvider>
              <Opener />
            </ChatAttachmentPeekProvider>
          </TooltipProvider>,
        );
        await settle();
      });
      await act(async () => {
        dom.window.document
          .querySelector<HTMLElement>("[data-open-attachment]")!
          .click();
        await settle();
      });
      // The registered Space owner, not a broken owner of the path `.`.
      expect(ownerFacts).toEqual([]);
      expect(
        dom.window.document.querySelector('[data-slot="alert"]'),
      ).toBeNull();
      expect(
        dom.window.document
          .querySelector('[data-slot="sheet-content"] [data-app]')
          ?.getAttribute("data-app"),
      ).toBe(".");
      expect(identityName(dom)).toBe("Site home");
      // Expand opens the home of the Space in main on the same App.
      await act(async () => {
        topBar(dom)
          .querySelector<HTMLElement>(`[aria-label="${m.peek_expand()}"]`)!
          .click();
        await settle();
      });
      const selection = getActiveContentSelection().selection;
      expect(
        selection?.kind === "scope-owner" ? selection.request.owner : null,
      ).toEqual({ kind: "space", spaceId: "site" });
      expect(
        selection?.kind === "scope-owner" ? selection.request.intent : null,
      ).toEqual({ kind: "target", surfaceId: "app" });
      expect(
        dom.window.document.querySelector('[data-slot="sheet-content"]'),
      ).toBeNull();
    } finally {
      htmlDocumentApp = null;
      await act(async () => root.unmount());
      closeActiveContent();
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });

  test("another writer's metadata reaches an open Peek without re-creating its editor", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    mounts = 0;
    let source: Page = {
      path: "Tasks/Item2.md",
      body: "saved body",
      meta: {
        title: "Item2",
        icon: null,
        created: "",
        updated: "",
        extra: {},
      },
    };
    mockNativeIpc(
      (command, args) => {
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "/target",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: null,
            lastKnownStatus: null,
          };
        if (command === "read_page") return structuredClone(source);
        if (command === "get_page_schema") return null;
        if (command === "get_scope_owner_facts") {
          const path = String(args && "path" in args ? args.path : "");
          return {
            identity: "pageFile",
            ownerPath: path,
            contentPath: path,
            hasApp: false,
          };
        }
        throw new Error(`Unexpected IPC: ${command}`);
      },
      { shouldMockEvents: true },
    );
    const root = createRoot(dom.window.document.getElementById("app")!);
    const page = source;
    try {
      await act(async () => {
        root.render(
          <TooltipProvider>
            <PagePeekSheet
              target={{
                page,
                nested: false,
                spaceId: "target",
                spacePath: "/target",
              }}
              readOnly={false}
              spacePath="/target"
              spaceId="target"
              projectPath="/target"
              onOpenChange={() => {}}
              onOpenPath={() => {}}
              onDuplicatePage={() => {}}
              onDeletePage={() => {}}
              onConvertedPage={() => {}}
              renderPeek={(context) => (
                <CompactScopePeek key={context.sessionKey} {...context} />
              )}
            />
          </TooltipProvider>,
        );
        await settle();
      });
      const editor = dom.window.document.querySelector("textarea")!;
      editor.value = "unsaved draft";
      expect(mounts).toBe(1);

      source = {
        ...source,
        body: "external body",
        meta: { ...source.meta, title: "Renamed by a Routine" },
      };
      const { emitNativeTestEvent: emit } =
        await import("@/platform/native/testing");
      await act(async () => {
        await emit("file:changed", { space: "/target", path: source.path });
        await settle();
      });
      expect(
        [...dom.window.document.querySelectorAll("header")].some((header) =>
          header.textContent?.includes("Renamed by a Routine"),
        ),
      ).toBe(true);
      expect(identityName(dom)).toBe("Renamed by a Routine");
      expect(dom.window.document.querySelector("textarea")).toBe(editor);
      expect(editor.value).toBe("unsaved draft");
      expect(mounts).toBe(1);
    } finally {
      await act(async () => root.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
  test("a Peek whose Page is gone closes only its own Sheet with a warning", async () => {
    for (const family of ["collection", "attachments"] as const) {
      const dom = new JSDOM("<!doctype html><div id=app></div>", {
        pretendToBeVisual: true,
        url: "http://localhost/",
      });
      const restore = installDomGlobals(dom);
      toasts.length = 0;
      let exists = true;
      const page: Page = {
        path: "Tasks/Item2.md",
        body: "",
        meta: {
          title: "Item2",
          icon: null,
          created: "",
          updated: "",
          extra: {},
        },
      };
      mockNativeIpc(
        (command, args) => {
          const path = String(args && "path" in args ? args.path : "");
          if (command === "repository_access_get")
            return {
              status: "local",
              repositoryId: "/space",
              generation: 1,
              checkedAt: null,
              expiresAt: null,
              reason: null,
              lastKnownStatus: null,
            };
          if (!exists && (command === "read_page" || command.endsWith("facts")))
            throw `File not found: ${path}`;
          if (command === "read_page") return page;
          if (command === "get_page_schema") return null;
          if (command === "get_scope_owner_facts")
            return {
              identity: "pageFile",
              ownerPath: path,
              contentPath: path,
              hasApp: false,
            };
          throw new Error(`Unexpected IPC: ${command}`);
        },
        { shouldMockEvents: true },
      );
      closeActiveContent();
      openPage("Tasks/README.md", "space");
      const mainSelection = getActiveContentSelection().selection;
      const root = createRoot(dom.window.document.getElementById("app")!);
      function Harness() {
        const [open, setOpen] = useState(true);
        return (
          <TooltipProvider>
            <div data-parent-collection />
            {family === "collection" ? (
              <PagePeekSheet
                target={open ? { page, nested: false } : null}
                readOnly={false}
                spacePath="/space"
                spaceId="space"
                projectPath="/space"
                onOpenChange={setOpen}
                onOpenPath={() => {}}
                onDuplicatePage={() => {}}
                onDeletePage={() => {}}
                onConvertedPage={() => {}}
                renderPeek={(context) => (
                  <CompactScopePeek key={context.sessionKey} {...context} />
                )}
              />
            ) : (
              <AttachmentsPeek
                owner={{
                  ownerKey: "page:Tasks",
                  identityKind: "page-directory",
                  projectPath: "/space",
                  spacePath: "/space",
                  spaceId: "space",
                  ownerPath: "Tasks",
                  contentPath: "Tasks/README.md",
                  hasDirectCollection: true,
                }}
                readOnly={false}
                target={
                  open
                    ? {
                        item: {
                          key: "page:Tasks/Item2.md",
                          path: page.path,
                          contentPath: page.path,
                          ownerPath: page.path,
                          sourcePath: page.path,
                          sourceShape: "file",
                          kind: "page",
                          hasApp: false,
                          icon: null,
                          displayName: "Item2",
                          modified: "",
                          sizeBytes: null,
                          format: "",
                          availability: "available",
                        },
                        owner: {
                          projectPath: "/space",
                          spacePath: "/space",
                          spaceId: "space",
                          ownerPath: "Tasks",
                          repositoryPath: "/space",
                        },
                        mode: "peek",
                        sourceGeneration: "one",
                        activation: { itemId: "page:Tasks/Item2.md" },
                      }
                    : null
                }
                onOpenChange={setOpen}
                renderOwnerPeek={(context) => (
                  <AttachmentOwnerPeek {...context} />
                )}
              />
            )}
          </TooltipProvider>
        );
      }
      try {
        await act(async () => {
          root.render(<Harness />);
          await settle();
        });
        const document = dom.window.document;
        expect(Boolean(document.querySelector("textarea"))).toBe(true);
        exists = false;
        const { emitNativeTestEvent: emit } =
          await import("@/platform/native/testing");
        await act(async () => {
          // A rename on macOS arrives as a change of the old path.
          await emit(
            family === "collection" ? "file:changed" : "file:deleted",
            { space: "/space", path: page.path },
          );
          await settle();
        });
        expect(
          document.querySelector('[data-slot="sheet-content"]'),
        ).toBeNull();
        expect(
          Boolean(document.querySelector("[data-parent-collection]")),
        ).toBe(true);
        expect(toasts).toEqual([
          m.page_deleted_externally_title({ title: "Item2" }),
        ]);
        expect(getActiveContentSelection().selection).toBe(mainSelection);
      } finally {
        await act(async () => root.unmount());
        closeActiveContent();
        clearNativeMocks();
        restore();
        dom.window.close();
      }
    }
  });
  test("a blocked Peek asks to close or expand it by its title, and leaving discards the draft", async () => {
    for (const family of ["collection", "attachments", "chat"] as const) {
      const dom = new JSDOM("<!doctype html><div id=app></div>", {
        pretendToBeVisual: true,
        url: "http://localhost/",
      });
      const restore = installDomGlobals(dom);
      let blocked = true;
      flushBody = async () => {
        if (blocked) throw new Error("save blocked");
      };
      discardBody = async () => {
        blocked = false;
      };
      const page: Page = {
        path: "Tasks/Item2.md",
        body: "draft",
        meta: {
          title: "Item2 title",
          icon: null,
          created: "",
          updated: "",
          extra: {},
        },
      };
      mockNativeIpc(
        (command, args) => {
          const path = String(args && "path" in args ? args.path : "");
          if (command === "repository_access_get")
            return {
              status: "local",
              repositoryId: "/space",
              generation: 1,
              checkedAt: null,
              expiresAt: null,
              reason: null,
              lastKnownStatus: null,
            };
          if (command === "read_page") return page;
          if (command === "get_page_schema") return null;
          if (command === "get_scope_owner_facts")
            return {
              identity: "pageFile",
              ownerPath: path,
              contentPath: path,
              hasApp: false,
            };
          if (command === "git_status")
            return {
              branch: "main",
              ahead: 0,
              behind: 0,
              hasStaged: false,
              hasUnstaged: false,
              hasConflicts: false,
              tracking: null,
              files: [],
            };
          throw new Error(`Unexpected IPC: ${command}`);
        },
        { shouldMockEvents: true },
      );
      closeActiveContent();
      const { registerRootSpace } = await import("@/features/space");
      const { ChatAttachmentOpenerContext } =
        await import("@/features/agent-sessions");
      const { ChatAttachmentPeekProvider } =
        await import("./chat-attachment-peek");
      const { useContext } = await import("react");
      registerRootSpace({
        id: "space",
        name: "Space",
        path: "/space",
      } as SpaceInfo);
      function Opener() {
        const open = useContext(ChatAttachmentOpenerContext);
        return (
          <button
            data-open-attachment
            onClick={() =>
              open?.({ path: "/space/Tasks/Item2.md", name: "Item2.md" })
            }
          />
        );
      }
      const root = createRoot(dom.window.document.getElementById("app")!);
      function Harness() {
        const [open, setOpen] = useState(true);
        if (family === "chat")
          return (
            <TooltipProvider>
              <ChatAttachmentPeekProvider>
                <Opener />
              </ChatAttachmentPeekProvider>
            </TooltipProvider>
          );
        return (
          <TooltipProvider>
            {family === "collection" ? (
              <PagePeekSheet
                target={open ? { page, nested: false } : null}
                readOnly={false}
                spacePath="/space"
                spaceId="space"
                projectPath="/space"
                onOpenChange={setOpen}
                onOpenPath={() => {}}
                onDuplicatePage={() => {}}
                onDeletePage={() => {}}
                onConvertedPage={() => {}}
                renderPeek={(context) => (
                  <CompactScopePeek key={context.sessionKey} {...context} />
                )}
              />
            ) : (
              <AttachmentsPeek
                owner={{
                  ownerKey: "page:Tasks",
                  identityKind: "page-directory",
                  projectPath: "/space",
                  spacePath: "/space",
                  spaceId: "space",
                  ownerPath: "Tasks",
                  contentPath: "Tasks/README.md",
                  hasDirectCollection: true,
                }}
                readOnly={false}
                target={
                  open
                    ? {
                        item: {
                          key: "page:Tasks/Item2.md",
                          path: page.path,
                          contentPath: page.path,
                          ownerPath: page.path,
                          sourcePath: page.path,
                          sourceShape: "file",
                          kind: "page",
                          hasApp: false,
                          icon: null,
                          displayName: "Item2",
                          modified: "",
                          sizeBytes: null,
                          format: "",
                          availability: "available",
                        },
                        owner: {
                          projectPath: "/space",
                          spacePath: "/space",
                          spaceId: "space",
                          ownerPath: "Tasks",
                          repositoryPath: "/space",
                        },
                        mode: "peek",
                        sourceGeneration: "one",
                        activation: { itemId: "page:Tasks/Item2.md" },
                      }
                    : null
                }
                onOpenChange={setOpen}
                renderOwnerPeek={(context) => (
                  <AttachmentOwnerPeek {...context} />
                )}
              />
            )}
          </TooltipProvider>
        );
      }
      const document = dom.window.document;
      const button = (text: string) =>
        [...document.querySelectorAll<HTMLButtonElement>("button")].find(
          (candidate) => candidate.textContent?.trim() === text,
        )!;
      const question = () =>
        document.querySelector<HTMLElement>("[data-page-discard-confirmation]");
      const click = async (element: HTMLElement) => {
        await act(async () => {
          element.click();
          await settle();
        });
        await act(settle);
      };
      try {
        await act(async () => {
          root.render(<Harness />);
          await settle();
        });
        if (family === "chat")
          await click(
            document.querySelector<HTMLElement>("[data-open-attachment]")!,
          );
        const bar = topBar(dom);
        await click(
          bar.querySelector<HTMLElement>(`[aria-label="${m.peek_expand()}"]`)!,
        );
        expect(question()?.dataset.pageDiscardConfirmation).toBe("expand");
        expect(question()?.querySelector("h2")?.textContent).toBe(
          "Expand “Item2 title” without saving?",
        );
        expect(Boolean(button("Expand without saving"))).toBe(true);
        await click(button("Stay"));
        expect(question()).toBeNull();
        expect(getActiveContentSelection().selection).toBeNull();

        await click(
          topBar(dom).querySelector<HTMLElement>(
            `[aria-label="${m.peek_close()}"]`,
          )!,
        );
        expect(question()?.dataset.pageDiscardConfirmation).toBe("close");
        expect(question()?.querySelector("h2")?.textContent).toBe(
          "Close “Item2 title” without saving?",
        );
        await click(button("Close without saving"));
        expect(question()).toBeNull();
        expect(
          document.querySelector('[data-slot="sheet-content"]'),
        ).toBeNull();
        if (family === "chat") {
          // Reopened with a new draft, it expands once the draft is discarded.
          blocked = true;
          await click(
            document.querySelector<HTMLElement>("[data-open-attachment]")!,
          );
          await click(
            topBar(dom).querySelector<HTMLElement>(
              `[aria-label="${m.peek_expand()}"]`,
            )!,
          );
          await click(button("Expand without saving"));
          expect(
            document.querySelector('[data-slot="sheet-content"]'),
          ).toBeNull();
          expect(getActiveContentSelection().selection?.kind).toBe("artifact");
        }
      } finally {
        flushBody = async () => {};
        discardBody = async () => {};
        await act(async () => root.unmount());
        closeActiveContent();
        clearNativeMocks();
        restore();
        dom.window.close();
      }
    }
  });
  test("the Peek of a nested Collection closes once its folder is gone and stays when only its README is", async () => {
    await nestedCollectionFolderGone(false);
  });

  test("the Peek of a nested Collection whose README holds unsaved work stays in the gone state when another writer takes its folder away", async () => {
    await nestedCollectionFolderGone(true);
  });

  async function nestedCollectionFolderGone(unsaved: boolean) {
    toasts.length = 0;
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    // The owner menu of a Collection header lives in the sidebar context.
    Object.defineProperty(dom.window, "matchMedia", {
      configurable: true,
      value: () => ({
        matches: false,
        addEventListener: () => {},
        removeEventListener: () => {},
      }),
    });
    let readme = true;
    let folder = true;
    const page: Page = {
      path: "Tasks/Sub/README.md",
      body: "Sub notes",
      meta: { title: "Sub", icon: null, created: "", updated: "", extra: {} },
    };
    mockNativeIpc(
      (command, args) => {
        const path = String(args && "path" in args ? args.path : "");
        if (command === "repository_access_get")
          return {
            status: "local",
            repositoryId: "/space",
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: null,
            lastKnownStatus: null,
          };
        if (command === "read_page") {
          if (!readme) throw `File not found: ${path}`;
          return page;
        }
        if (command === "get_page_schema") return null;
        if (command === "get_scope_owner_facts") {
          // Svode's `file_not_found` arrives as its bare message.
          if (!folder) throw `File not found: ${path}`;
          return {
            identity: "collectionDirectory",
            ownerPath: "Tasks/Sub",
            contentPath: "Tasks/Sub/README.md",
            hasApp: false,
          };
        }
        // Changes of the Peek owner and the like are not under test.
        return null;
      },
      { shouldMockEvents: true },
    );
    let dismissed = 0;
    const root = createRoot(dom.window.document.getElementById("app")!);
    const { emitNativeTestEvent: emit } =
      await import("@/platform/native/testing");
    const deleted = async (path: string) => {
      await act(async () => {
        await emit("file:deleted", { space: "/space", path });
        await settle();
      });
    };
    const alert = () =>
      dom.window.document.querySelector('[data-slot="alert"]');
    try {
      await act(async () => {
        root.render(
          <SidebarProvider>
            <TooltipProvider>
              <CompactScopePeek
                path="Tasks/Sub/README.md"
                spaceId="space"
                spacePath="/space"
                projectPath="/space"
                sessionKey="peek"
                onExpand={() => {}}
                onClose={() => {}}
                registerNavigationGuard={() => () => {}}
                dismiss={() => {
                  dismissed += 1;
                }}
              />
            </TooltipProvider>
          </SidebarProvider>,
        );
        await settle();
      });
      expect(dismissed).toBe(0);

      if (unsaved) {
        // The folder with the README holding unsaved body work is removed
        // outside Svode: the Peek stays with it, its README in the gone state.
        bodyWork = true;
        readme = false;
        folder = false;
        await deleted("Tasks/Sub/s1.md");
        await deleted("Tasks/Sub/README.md");
        expect(dismissed).toBe(0);
        expect(
          Boolean(
            dom.window.document.querySelector(
              '[data-editor="Tasks/Sub/README.md"]',
            ),
          ),
        ).toBe(true);
        expect(toasts).toEqual([m.page_gone_kept_title({ title: "Sub" })]);
        return;
      }

      // Only its README is gone: the Peek stays.
      readme = false;
      await deleted("Tasks/Sub/README.md");
      expect(dismissed).toBe(0);

      // The folder is removed outside Svode, `rm -r` reports its files: the
      // Peek closes without the resolver error.
      folder = false;
      await deleted("Tasks/Sub/s1.md");
      await deleted("Tasks/Sub/README.md");
      expect(dismissed).toBe(1);
      expect(alert()?.textContent?.includes("File not found") ?? false).toBe(
        false,
      );
    } finally {
      bodyWork = false;
      await act(async () => root.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  }

  test("peek replacement is guarded, ignores late targets and keeps canonical handoff in one session", async () => {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    const { usePeekNavigation } = await import("@/features/scope-surfaces");
    let navigation: ReturnType<typeof usePeekNavigation<{ path: string }>>;
    let allowed = false;
    let deferred: Promise<boolean> | null = null;
    let calls = 0;
    function Harness({ path }: { path: string }) {
      const requested = useMemo(() => ({ path }), [path]);
      const current = usePeekNavigation(requested, (target) => target.path);
      navigation = current;
      const { registerNavigationGuard } = current;
      useEffect(
        () =>
          registerNavigationGuard(async () => {
            calls++;
            return deferred ?? allowed;
          }),
        [registerNavigationGuard],
      );
      return <output>{current.target?.path}</output>;
    }
    const root = createRoot(dom.window.document.getElementById("app")!);
    const render = async (path: string) => {
      await act(async () => {
        root.render(<Harness path={path} />);
        await settle();
      });
    };
    try {
      await render("a");
      const originalSession = navigation!.sessionKey;
      await render("b");
      expect(navigation!.target?.path).toBe("a");
      allowed = true;
      await render("c");
      expect(navigation!.target?.path).toBe("c");
      expect(navigation!.sessionKey === originalSession).toBe(false);
      const session = navigation!.sessionKey;
      navigation!.adoptIdentity("renamed");
      await render("renamed");
      expect(navigation!.sessionKey).toBe(session);
      let resolve: (value: boolean) => void = () => {};
      deferred = new Promise<boolean>((done) => {
        resolve = done;
      });
      const before = calls;
      await render("late");
      await render("latest");
      await act(async () => {
        resolve(true);
        await settle();
      });
      expect(navigation!.target?.path).toBe("latest");
      expect(calls - before).toBe(1);
    } finally {
      await act(async () => root.unmount());
      restore();
      dom.window.close();
    }
  });

  function topBar(dom: JSDOM) {
    return dom.window.document.querySelector<HTMLElement>(
      '[data-slot="sheet-content"] [data-peek-top-bar]',
    )!;
  }
  function identityName(dom: JSDOM) {
    return topBar(dom).querySelector("[data-peek-identity] [title]")
      ?.textContent;
  }
  function precedes(left: Element, right: Element) {
    return Boolean(
      left.compareDocumentPosition(right) & Node.DOCUMENT_POSITION_FOLLOWING,
    );
  }
  function tabs(dom: JSDOM) {
    return Array.from(
      dom.window.document.querySelectorAll<HTMLButtonElement>('[role="tab"]'),
    );
  }
  async function clickTab(dom: JSDOM, index: number) {
    await act(async () => {
      tabs(dom)[index]!.dispatchEvent(
        new dom.window.MouseEvent("mousedown", { bubbles: true, button: 0 }),
      );
      await settle();
    });
  }
  async function settle() {
    for (let i = 0; i < 5; i += 1)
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
}
