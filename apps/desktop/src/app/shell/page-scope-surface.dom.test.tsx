import { expect, test } from "bun:test";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { Page } from "@/features/page";

if (process.env.SVODE_PAGE_SCOPE_TEST !== "1") {
  test("Artifact Page Scope integration", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PAGE_SCOPE_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const { mock } = bunTest;
  let mounts = 0;
  let unmounts = 0;
  let flushBody: () => Promise<void> = async () => {};
  let convert: (path: string) => void = () => {};
  let appBroken = false;
  const lifecycle: string[] = [];
  type Props = Record<string, unknown>;
  let headerProps: Props = {};
  let panelProps: Props = {};
  let actionsProps: Props = {};
  let deleteDialogProps: Props = {};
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
        },
      ): () => void;
      onDocumentPathChange(path: string): void;
      documentPathHandoff: { previousPath: string; path: string } | null;
    }) {
      convert = props.onDocumentPathChange;
      const { registerPersistence } = props;
      useEffect(() => {
        mounts += 1;
        const unregister = registerPersistence("body", {
          flush: () => flushBody(),
          discard: async () => {},
        });
        return () => {
          unmounts += 1;
          unregister();
        };
      }, [registerPersistence]);
      return (
        <textarea
          data-editor={props.documentPath}
          data-handoff={
            props.documentPathHandoff
              ? `${props.documentPathHandoff.previousPath} -> ${props.documentPathHandoff.path}`
              : ""
          }
          defaultValue={props.initialPage.body}
          readOnly={props.readOnly}
        />
      );
    },
  }));
  mock.module("@/features/document", () => ({
    probeDocumentTarget: () => ({ status: "no_match" }),
    htmlDocumentApp: async () => null,
    isHtmlDocumentPath: (path: string) => /\.html?$/i.test(path),
    localHtmlDocumentFile: () => null,
  }));
  mock.module("@/features/media", () => ({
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
    PagePropertyPanel: (props: Props) => {
      panelProps = props;
      const result = props.schemaResult as {
        schema: { columns: unknown[] };
      };
      return <div data-columns={result.schema.columns.length} />;
    },
  }));
  mock.module("@/features/properties/panel", () => ({
  }));
  mock.module("@/features/page/ui/page-identity-header", () => ({
    PageIdentityHeader: (props: {
      title: string;
      titleError?: string | null;
      actions: ReactNode;
      metadata?: ReactNode;
      readOnly: boolean;
    }) => {
      headerProps = props as unknown as Props;
      return (
        <header data-read-only={props.readOnly}>
          {props.title}
          {props.titleError ? <p data-title-error>{props.titleError}</p> : null}
          {props.actions}
          {props.metadata}
        </header>
      );
    },
    PageIdentityHeaderSkeleton: () => <header>Loading</header>,
  }));
  mock.module("@/features/page/ui/page-detail-actions", () => ({
    PageDetailActions: (props: Props) => {
      actionsProps = props;
      return null;
    },
  }));
  mock.module("@/features/page/ui/page-system-fields", () => ({
    PageSystemFields: () => null,
  }));
  mock.module("@/features/content-actions/ui/content-delete-dialog", () => ({
    ContentDeleteDialog: (props: Props) => {
      deleteDialogProps = props;
      const confirmation = props.confirmation as {
        object: { kind: string };
        value: Page;
      } | null;
      return confirmation ? (
        <div
          data-delete={confirmation.value.path}
          data-delete-kind={confirmation.object.kind}
        />
      ) : null;
    },
  }));
  // Radix portals need DOM globals before import; the real dialog has its
  // own DOM test, this one follows the leave flow through the shell.
  mock.module("@/features/page/ui/page-discard-dialog", () => ({
    PageDiscardDialog: ({
      confirmation,
      onResolve,
    }: {
      confirmation: { action: string } | null;
      onResolve: (discard: boolean) => void;
    }) =>
      confirmation ? (
        <div data-page-discard-confirmation={confirmation.action}>
          <button onClick={() => onResolve(false)}>Stay</button>
          <button onClick={() => onResolve(true)}>Leave without saving</button>
        </div>
      ) : null,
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
  const { ArtifactSurface } = await import("@/features/artifact/app-shell");
  const {
    useActiveContentSelection,
    closeActiveContent,
    getActiveContentPath,
  } = await import("@/features/artifact");
  const { useScopeOwner } = await import("@/features/scope-surfaces");
  const { followContentRelocation, openPage, publishPageTitleOutcome } =
    await import("@/features/page/navigation");
  const { trackOwnContentRelocation } =
    await import("@/features/page/page-api");
  const { useMainHeaderContribution } =
    await import("./main-header-contribution");
  const { PageScopeSurface } = await import("./page-scope-surface");
  const { getSpaceTreeSyncSnapshot, registerRootSpace } =
    await import("@/features/space");
  const m = await import("@/paraglide/messages.js");
  function page(path: string): Page {
    return {
      path,
      body: "initial body",
      meta: { title: path, icon: null, created: "", updated: "", extra: {} },
    };
  }
  async function fixture(
    initialPath: string,
    folder = false,
    options: {
      readFailures?: number;
      missing?: boolean;
      schemaColumns?: number;
      fieldError?: unknown;
      deleteRemovesFile?: boolean;
    } = {},
  ) {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    appBroken = false;
    mounts = 0;
    unmounts = 0;
    lifecycle.length = 0;
    flushBody = async () => {};
    let hasApp = folder;
    let ownerFactReads = 0;
    let status = "local";
    let reads = 0;
    let readFailures = options.readFailures ?? 0;
    let missing = options.missing ?? false;
    let externalTitle: string | null = null;
    const calls: { command: string; args: Record<string, unknown> }[] = [];
    headerProps = {};
    panelProps = {};
    actionsProps = {};
    deleteDialogProps = {};
    const spacePath = `/df104-${Date.now()}-${Math.random()}`;
    registerRootSpace({
      id: "root",
      name: "Root",
      icon: "",
      description: "",
      path: spacePath,
      hasSpaces: false,
      hasSchema: false,
      lastOpened: null,
      status: "ready",
      lfsState: "n/a",
    });
    mockNativeIpc(
      (command, args) => {
        calls.push({
          command,
          args: (args ?? {}) as Record<string, unknown>,
        });
        const input = (args ?? {}) as Record<string, unknown>;
        if (command === "navigation_expanded_paths") return [];
        if (command === "navigation_save_expanded_paths") return null;
        if (command === "list_tree_children")
          return input.parentPath === null
            ? [
                {
                  name: "Taken.md",
                  path: "Taken.md",
                  title: "Taken",
                  icon: null,
                  has_changes: false,
                  has_schema: false,
                },
              ]
            : [];
        if (command === "update_page_field") {
          if (options.fieldError) throw options.fieldError;
          const updated = page(String(input.filePath));
          return input.field === "icon"
            ? { ...updated, meta: { ...updated.meta, icon: input.value } }
            : updated;
        }
        if (command === "delete_content") {
          if (!options.deleteRemovesFile) return null;
          missing = true;
          // The watcher reports the file gone before the command returns.
          return import("@/platform/native/events")
            .then(({ emit }) =>
              emit("file:deleted", { space: spacePath, path: input.path }),
            )
            .then(() => null);
        }
        if (command === "get_backlinks") return [];
        if (command === "duplicate_page")
          return { ...page("Note copy.md"), warnings: [] };
        if (command === "repository_access_get")
          return {
            status,
            repositoryId: spacePath,
            generation: 1,
            checkedAt: null,
            expiresAt: null,
            reason: status === "local" ? null : "auth_required",
            lastKnownStatus: null,
          };
        if (command === "read_page") {
          reads += 1;
          if (missing) throw `File not found: ${String(input.path)}`;
          if (readFailures > 0) {
            readFailures -= 1;
            throw new Error("Invalid frontmatter");
          }
          const read = page(String(args && "path" in args ? args.path : ""));
          return externalTitle
            ? { ...read, meta: { ...read.meta, title: externalTitle } }
            : read;
        }
        if (command === "get_page_schema")
          return options.schemaColumns !== undefined
            ? {
                schema: {
                  columns: Array.from(
                    { length: options.schemaColumns },
                    (_, index) => ({ name: `Field ${index}`, type: "text" }),
                  ),
                  views: [],
                },
              }
            : null;
        if (command === "get_scope_owner_facts") {
          ownerFactReads += 1;
          const path = String(input.path);
          const folder = /.\/readme\.md$/i.test(path);
          return {
            identity: folder ? "pageDirectory" : "pageFile",
            ownerPath: folder ? path.replace(/\/readme\.md$/i, "") : path,
            contentPath: path,
            hasApp: folder && hasApp,
          };
        }
        throw new Error(`Unexpected IPC: ${command}`);
      },
      { shouldMockEvents: true },
    );
    closeActiveContent();
    openPage(initialPath, "root");
    function Harness() {
      const { selection, activePathRetarget } = useActiveContentSelection();
      const changes = useMainHeaderContribution()?.changes;
      const targetPath =
        selection?.kind === "artifact"
          ? selection.request.intent.target.path
          : null;
      const { owner } = useScopeOwner({
        target: targetPath
          ? {
              spaceId: "root",
              spacePath,
              projectPath: spacePath,
              path: targetPath,
            }
          : null,
        retainPrevious: activePathRetarget?.path === targetPath,
      });
      if (selection?.kind === "artifact" && !owner)
        return <output data-owner-loading />;
      if (selection?.kind !== "artifact")
        return (
          <output
            data-selection={
              selection
                ? `${selection.kind}:${selection.request.owner.kind}`
                : ""
            }
          />
        );
      const request = selection.request;
      return (
        <div data-scroll style={{ overflowY: "auto", height: 400 }}>
          <output
            data-changes={changes?.path}
            data-changes-kind={changes?.kind}
            data-changes-shape={
              changes && "sourceShape" in changes ? changes.sourceShape : ""
            }
          />
          <ArtifactSurface
            request={request}
            spacePath={spacePath}
            projectPath={spacePath}
            spaceId="root"
            pageSessionKey={`root:${request.sessionKey}`}
            retainSurfaceDuringRetarget={
              activePathRetarget?.path === request.intent.target.path
            }
            renderPageSurface={(layout) =>
              owner ? (
                <PageScopeSurface
                  {...layout}
                  owner={owner}
                  sessionKey={request.sessionKey}
                />
              ) : null
            }
          />
        </div>
      );
    }
    const root = createRoot(dom.window.document.getElementById("app")!);
    async function render() {
      await act(async () => {
        root.render(<Harness />);
        await settle();
      });
      await act(settle);
    }
    await render();
    return {
      dom,
      spacePath,
      render,
      calls,
      /** Parents the Page asked the sidebar tree to reload since `from`. */
      treeReloads: (from: number) =>
        calls
          .slice(from)
          .filter(({ command }) => command === "list_tree_children")
          .map(({ args }) => args.parentPath),
      reads: () => reads,
      writeExternally: async (path: string, title: string) => {
        externalTitle = title;
        const { emitNativeTestEvent: emit } = await import("@/platform/native/testing");
        await act(async () => {
          await emit("file:changed", { space: spacePath, path });
          await settle();
        });
      },
      disappear: async (path: string, event: string) => {
        missing = true;
        const { emitNativeTestEvent: emit } = await import("@/platform/native/testing");
        await act(async () => {
          await emit(event, { space: spacePath, path });
          await settle();
        });
      },
      marker: async (value: boolean) => {
        hasApp = value;
        const path = getActiveContentPath() ?? "";
        const { emitNativeTestEvent: emit } = await import("@/platform/native/testing");
        await act(async () => {
          await emit(value ? "file:created" : "file:deleted", {
            space: spacePath,
            path: `${path.replace(/\/readme\.md$/i, "")}/app.yaml`,
          });
          await settle();
        });
      },
      ownerFactReads: () => ownerFactReads,
      access: async (value: string) => {
        status = value;
        await act(async () => {
          dom.window.dispatchEvent(new dom.window.Event("focus"));
          await settle();
        });
      },
      remount: async () => {
        await act(async () => root.render(null));
        await render();
      },
      cleanup: async () => {
        await act(async () => root.unmount());
        closeActiveContent();
        clearNativeMocks();
        restore();
        dom.window.close();
      },
    };
  }
  test("Artifact Page conversion/rename retains editor transaction and common owner contributions", async () => {
    const f = await fixture("Note.md");
    try {
      // The first Page lazy-loads its surface before the editor mounts.
      const selector = 'textarea[data-editor="Note.md"]';
      const deadline = performance.now() + 2_000;
      while (
        !f.dom.window.document.querySelector(selector) &&
        performance.now() < deadline
      )
        await act(settle);
      const editor =
        f.dom.window.document.querySelector<HTMLTextAreaElement>(selector)!;
      expect(editor !== null).toBe(true);
      expect(
        f.dom.window.document.querySelector('[role="tablist"]'),
      ).toBeNull();
      editor.value = "pending transaction";
      editor.setSelectionRange(2, 8);
      await act(async () => {
        convert("Note/README.md");
        await settle();
      });
      expect(f.dom.window.document.querySelector("textarea")).toBe(editor);
      expect(editor.dataset.editor).toBe("Note/README.md");
      expect(mounts).toBe(1);
      expect(f.reads()).toBe(1);
      expect(tabs(f.dom).length).toBe(2);
      await f.marker(true);
      expect(tabs(f.dom).length).toBe(3);
      const scroller =
        f.dom.window.document.querySelector<HTMLElement>("[data-scroll]")!;
      scroller.scrollTop = 320;
      await clickTab(f.dom, 1);
      scroller.scrollTop = 0;
      expect(editor.closest("[hidden]") !== null).toBe(true);
      await act(async () => {
        publishPageTitleOutcome(
          f.spacePath,
          "Note/README.md",
          page("Renamed/README.md"),
        );
        await settle();
      });
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      expect(editor.dataset.editor).toBe("Renamed/README.md");
      expect(
        f.dom.window.document
          .querySelector("[data-changes]")
          ?.getAttribute("data-changes"),
      ).toBe("Renamed/README.md");
      expect(
        f.dom.window.document
          .querySelector("[data-changes]")
          ?.getAttribute("data-changes-kind"),
      ).toBe("page");
      expect(
        f.dom.window.document
          .querySelector("[data-changes]")
          ?.getAttribute("data-changes-shape"),
      ).toBe("directory");
      await clickTab(f.dom, 2);
      expect(
        f.dom.window.document
          .querySelector("[data-attachments]")
          ?.getAttribute("data-attachments"),
      ).toBe("Renamed/README.md");
      expect(
        f.dom.window.document
          .querySelector("[data-attachments]")
          ?.getAttribute("data-collection"),
      ).toBe("false");
      expect(lifecycle).toEqual(["mount:app", "unmount:app"]);
      await clickTab(f.dom, 0);
      expect(scroller.scrollTop).toBe(320);
      expect(editor.closest("[hidden]")).toBeNull();
      expect(editor.value).toBe("pending transaction");
      expect(editor.selectionStart).toBe(2);
      expect(editor.selectionEnd).toBe(8);
      expect(mounts).toBe(1);
      expect(unmounts).toBe(0);
    } finally {
      await f.cleanup();
    }
  });
  test("Page serializes pending flush, retains failed save recovery and respects Collection guard", async () => {
    const f = await fixture("Guard/README.md", true);
    try {
      // An App with a README opens on its App; the guard leaves its Readme.
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      await clickTab(f.dom, 0);
      let calls = 0;
      let release!: () => void;
      flushBody = () => {
        calls += 1;
        return new Promise<void>((resolve) => {
          release = resolve;
        });
      };
      await clickTab(f.dom, 1);
      await clickTab(f.dom, 2);
      expect(calls).toBe(1);
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      await act(async () => {
        release();
        await settle();
      });
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      await clickTab(f.dom, 0);
      flushBody = async () => {
        throw new Error("write failed");
      };
      await clickTab(f.dom, 1);
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      // The failed save is the title row indicator, not an alert above the body.
      expect(
        f.dom.window.document.querySelector("[data-page-save-block=write]") !==
          null,
      ).toBe(true);
      expect(f.dom.window.document.querySelector('[role="alert"]')).toBeNull();
      expect(
        f.dom.window.document.querySelector('[aria-busy="true"]'),
      ).toBeNull();
      flushBody = async () => {};
      await clickTab(f.dom, 1);
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      expect(mounts).toBe(1);
    } finally {
      await f.cleanup();
    }
  });
  test("a blocked Page asks before leaving: staying keeps its session, discarding opens the latest target", async () => {
    const f = await fixture("Blocked.md");
    const doc = f.dom.window.document;
    const editor = () =>
      doc.querySelector("[data-editor]")?.getAttribute("data-editor");
    const button = (text: string) =>
      [...doc.querySelectorAll<HTMLButtonElement>("button")].find(
        (candidate) => candidate.textContent?.trim() === text,
      )!;
    try {
      flushBody = async () => {
        throw { kind: "source_busy", path: "Blocked.md" };
      };
      await act(async () => {
        openPage("Other.md", "root");
        await settle();
      });
      expect(
        doc.querySelector("[data-page-discard-confirmation=leave]") !== null,
      ).toBe(true);
      expect(editor()).toBe("Blocked.md");
      await act(async () => {
        button("Stay").click();
        await settle();
      });
      expect(doc.querySelector("[data-page-discard-confirmation]")).toBeNull();
      expect(editor()).toBe("Blocked.md");
      expect(doc.querySelector("[data-page-save-block=write]") !== null).toBe(
        true,
      );

      await act(async () => {
        closeActiveContent();
        await settle();
      });
      expect(
        doc.querySelector("[data-page-discard-confirmation=leave]") !== null,
      ).toBe(true);
      await act(async () => {
        openPage("Latest.md", "root");
        await settle();
      });
      const readsBefore = f.reads();
      await act(async () => {
        button("Leave without saving").click();
        await settle();
      });
      await f.render();
      expect(editor()).toBe("Latest.md");
      // The metadata draft was dropped by reading the saved Page again.
      expect(f.reads() > readsBefore).toBe(true);
      expect(mounts).toBe(2);
    } finally {
      await f.cleanup();
    }
  });
  test("Page open applies default once, remount preserves selection, marker fallback and repository recovery work", async () => {
    const f = await fixture("Open/README.md", true);
    try {
      // A new opening of an App with a README shows its App.
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      await clickTab(f.dom, 0);
      await act(async () => {
        openPage("Open/README.md", "root");
        await settle();
      });
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      await f.remount();
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      await clickTab(f.dom, 1);
      await f.marker(false);
      expect(tabs(f.dom).length).toBe(2);
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      await f.marker(true);
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
      await f.access("read_only");
      expect(f.dom.window.document.querySelector("textarea")?.readOnly).toBe(
        true,
      );
      await clickTab(f.dom, 2);
      expect(
        f.dom.window.document
          .querySelector("[data-attachments]")
          ?.getAttribute("data-read-only"),
      ).toBe("true");
      await f.access("local");
      expect(f.dom.window.document.querySelector("textarea")?.readOnly).toBe(
        false,
      );
      const before = unmounts;
      await act(async () => {
        openPage("Other/README.md", "root");
        await settle();
      });
      await act(settle);
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      expect(unmounts).toBe(before + 1);
      // A new opening is not overridden by the remembered Attachments.
      await act(async () => {
        openPage("Open/README.md", "root");
        await settle();
      });
      await act(settle);
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      // An explicit Readme intent opens its Readme.
      await act(async () => {
        openPage("Other/README.md", "root", {
          scopeOpenIntent: { kind: "target", surfaceId: "readme" },
        });
        await settle();
      });
      await act(settle);
      expect(tabs(f.dom)[0]?.getAttribute("aria-selected")).toBe("true");
    } finally {
      await f.cleanup();
    }
  });
  test("a pending Page flush follows rename to the current owner key", async () => {
    const f = await fixture("Pending/README.md", true);
    try {
      await clickTab(f.dom, 0);
      let release!: () => void;
      flushBody = () =>
        new Promise<void>((resolve) => {
          release = resolve;
        });
      await clickTab(f.dom, 1);
      await act(async () => {
        publishPageTitleOutcome(
          f.spacePath,
          "Pending/README.md",
          page("Saved/README.md"),
        );
        await settle();
      });
      await act(async () => {
        release();
        await settle();
      });
      expect(tabs(f.dom)[1]?.getAttribute("aria-selected")).toBe("true");
      expect(
        f.dom.window.document
          .querySelector("[data-app]")
          ?.getAttribute("data-app"),
      ).toBe("Saved");
      expect(mounts).toBe(1);
    } finally {
      flushBody = async () => {};
      await f.cleanup();
    }
  });

  test("an App render failure stays inside its common surface boundary", async () => {
    const f = await fixture("Broken/README.md", true);
    const previousError = console.error;
    console.error = () => {};
    try {
      await clickTab(f.dom, 0);
      const editor = f.dom.window.document.querySelector("textarea");
      appBroken = true;
      await clickTab(f.dom, 1);
      expect(tabs(f.dom).length).toBe(3);
      expect(f.dom.window.document.querySelector("textarea")).toBe(editor);
      await clickTab(f.dom, 2);
      expect(
        f.dom.window.document.querySelector("[data-attachments]") !== null,
      ).toBe(true);
      await clickTab(f.dom, 0);
      expect(f.dom.window.document.querySelector("textarea")).toBe(editor);
      expect(mounts).toBe(1);
    } finally {
      console.error = previousError;
      await f.cleanup();
    }
  });

  test("a full Page shows another writer's metadata in place without re-creating its editor", async () => {
    const f = await fixture("Note.md");
    const doc = f.dom.window.document;
    try {
      expect(
        doc.querySelector("[data-changes]")?.getAttribute("data-changes-shape"),
      ).toBe("file");
      const editor = doc.querySelector("textarea")!;
      editor.value = "local body draft";
      await f.writeExternally("Note.md", "Renamed by Routine");
      expect(
        doc
          .querySelector("header")
          ?.textContent?.includes("Renamed by Routine"),
      ).toBe(true);
      expect(doc.querySelector("textarea")).toBe(editor);
      expect(editor.value).toBe("local body draft");
      expect(mounts).toBe(1);
      expect(f.reads()).toBe(2);
    } finally {
      await f.cleanup();
    }
  });

  test("a full Page that cannot be read shows the error with Retry and loads on retry", async () => {
    const f = await fixture("Broken.md", false, { readFailures: 1 });
    const doc = f.dom.window.document;
    try {
      expect(doc.querySelector("textarea")).toBeNull();
      expect(doc.body.textContent?.includes("Could not read this page")).toBe(
        true,
      );
      expect(doc.body.textContent?.includes("Invalid frontmatter")).toBe(true);
      expect(doc.body.textContent?.includes("Create README.md")).toBe(false);
      const retry = [...doc.querySelectorAll("button")].find(
        (button) => button.textContent?.trim() === "Retry",
      )!;
      await act(async () => {
        retry.click();
        await settle();
      });
      expect(doc.querySelector("textarea")?.dataset.editor).toBe("Broken.md");
      expect(f.reads()).toBe(2);
    } finally {
      await f.cleanup();
    }
  });

  test("a missing root readme.md hands over to the Space owner", async () => {
    const f = await fixture("readme.md", false, { missing: true });
    try {
      await act(settle);
      expect(
        f.dom.window.document
          .querySelector("[data-selection]")
          ?.getAttribute("data-selection"),
      ).toBe("scope-owner:space");
    } finally {
      await f.cleanup();
    }
  });

  test("a full Page whose file is gone closes with a warning; a gone root readme.md opens the Space owner", async () => {
    for (const [path, event] of [
      ["Note.md", "file:changed"],
      ["Folder/README.md", "file:deleted"],
      ["readme.md", "file:deleted"],
    ] as const) {
      toasts.length = 0;
      const f = await fixture(path, path.includes("/"));
      const doc = f.dom.window.document;
      try {
        // The folder of the fixture is an App, which opens on its App.
        if (path.includes("/")) await clickTab(f.dom, 0);
        expect(doc.querySelector("textarea")?.dataset.editor).toBe(path);
        await f.disappear(path, event);
        expect(
          doc.querySelector("[data-selection]")?.getAttribute("data-selection"),
        ).toBe(path === "readme.md" ? "scope-owner:space" : "");
        expect(toasts).toEqual([
          m.page_deleted_externally_title({ title: path }),
        ]);
      } finally {
        await f.cleanup();
      }
    }
  });

  test("a full Page inside a folder moved here saves its pending work first and goes on at the new path in the same editor", async () => {
    toasts.length = 0;
    const f = await fixture("docs/sub/a.md");
    const doc = f.dom.window.document;
    try {
      const editor = doc.querySelector<HTMLTextAreaElement>("textarea")!;
      editor.value = "typed before the move";
      const steps: string[] = [];
      let saved!: () => void;
      flushBody = () => {
        steps.push("save");
        return new Promise<void>((resolve) => {
          saved = () => {
            steps.push("saved");
            resolve();
          };
        });
      };
      const reads = f.reads();
      let moving!: Promise<void>;
      await act(async () => {
        moving = trackOwnContentRelocation(
          { spacePath: f.spacePath, path: "docs" },
          async () => {
            steps.push("move");
          },
        );
        await settle();
      });
      // The folder waits for the save in flight, so the work lands in the
      // file that moves and the old path is not written after.
      expect(steps).toEqual(["save"]);
      await act(async () => {
        saved();
        await moving;
        followContentRelocation(f.spacePath, "root", "docs", "notes");
        await settle();
      });
      await act(settle);
      expect(steps).toEqual(["save", "saved", "move"]);
      expect(getActiveContentPath()).toBe("notes/sub/a.md");
      expect(doc.querySelector("textarea")).toBe(editor);
      expect(editor.dataset.editor).toBe("notes/sub/a.md");
      expect(editor.dataset.handoff).toBe("docs/sub/a.md -> notes/sub/a.md");
      expect(editor.value).toBe("typed before the move");
      expect(mounts).toBe(1);
      expect(unmounts).toBe(0);
      expect(f.reads()).toBe(reads);
      expect(toasts).toEqual([]);
    } finally {
      flushBody = async () => {};
      await f.cleanup();
    }
  });

  test("a full Page deleted from its own menu closes without a message", async () => {
    toasts.length = 0;
    const f = await fixture("Note.md", false, { deleteRemovesFile: true });
    const doc = f.dom.window.document;
    try {
      await act(async () => {
        (actionsProps.onDeletePage as (page: Page) => void)(page("Note.md"));
        await settle();
      });
      await act(async () => {
        // The confirm action of the alert dialog also closes it.
        (deleteDialogProps.onConfirm as (page: Page) => void)(page("Note.md"));
        (deleteDialogProps.onCancel as () => void)();
        await settle();
      });
      await act(settle);
      expect(
        f.calls.find(({ command }) => command === "delete_content")?.args.path,
      ).toBe("Note.md");
      expect(doc.querySelector("textarea")).toBeNull();
      expect(
        doc.querySelector("[data-selection]")?.getAttribute("data-selection"),
      ).toBe("");
      expect(toasts).toEqual([]);
    } finally {
      await f.cleanup();
    }
  });

  test("a full Page title name conflict stays inline and does not block leaving", async () => {
    const f = await fixture("Note.md", false, {
      fieldError: {
        kind: "page_name_conflict",
        conflict: {
          parentPath: "",
          conflicts: [{ path: "Other.md", title: "Other" }],
        },
      },
    });
    const doc = f.dom.window.document;
    const titleError = () =>
      doc.querySelector("[data-title-error]")?.textContent ?? "";
    try {
      await act(async () => {
        await getSpaceTreeSyncSnapshot().loadTreeChildren("root", "");
      });
      await act(async () => {
        (headerProps.onTitleChange as (value: string) => void)("taken");
        await settle();
      });
      expect(titleError().includes("Taken.md")).toBe(true);
      expect(
        f.calls.some(({ command }) => command === "update_page_field"),
      ).toBe(false);
      await act(async () => {
        (headerProps.onTitleChange as (value: string) => void)("Other");
        await settle();
      });
      expect(titleError().includes("Other.md")).toBe(true);
      expect(doc.querySelector('[role="alert"]')).toBeNull();
      await act(async () => {
        openPage("Next.md", "root");
        await settle();
      });
      expect(doc.querySelector("[data-page-discard-confirmation]")).toBeNull();
      expect(doc.querySelector("textarea")?.dataset.editor).toBe("Next.md");
    } finally {
      await f.cleanup();
    }
  });

  test("full Page metadata save syncs the tree and a schema change from the panel is shown", async () => {
    const f = await fixture("Folder/Note.md", false, { schemaColumns: 1 });
    const doc = f.dom.window.document;
    try {
      expect(
        doc.querySelector("[data-columns]")?.getAttribute("data-columns"),
      ).toBe("1");
      const before = f.calls.length;
      await act(async () => {
        (headerProps.onIconChange as (value: string) => void)("🚀");
        await settle();
      });
      expect(
        f.calls.find(({ command }) => command === "update_page_field")?.args
          .field,
      ).toBe("icon");
      expect(f.treeReloads(before)).toEqual(["Folder"]);
      await act(async () => {
        (panelProps.onSchemaChange as (value: unknown) => void)({
          schema: {
            columns: [
              { name: "Field 0", type: "text" },
              { name: "Field 1", type: "text" },
            ],
            views: [],
          },
        });
        await settle();
      });
      expect(
        doc.querySelector("[data-columns]")?.getAttribute("data-columns"),
      ).toBe("2");
    } finally {
      await f.cleanup();
    }
  });

  test("a Collection item without properties shows the panel only outside read-only", async () => {
    const plain = await fixture("Folder/Note.md");
    try {
      expect(plain.dom.window.document.querySelector("[data-columns]")).toBe(
        null,
      );
    } finally {
      await plain.cleanup();
    }

    const f = await fixture("Folder/Note.md", false, { schemaColumns: 0 });
    const panel = () => f.dom.window.document.querySelector("[data-columns]");
    try {
      expect(panel()?.getAttribute("data-columns")).toBe("0");
      expect(panelProps.readOnly).toBe(false);
      await f.access("read_only");
      expect(panel()).toBe(null);
      await f.access("local");
      expect(panel()?.getAttribute("data-columns")).toBe("0");
    } finally {
      await f.cleanup();
    }
  });

  test("full Page delete confirms a Page or a Collection item by its schema", async () => {
    for (const [schemaColumns, kind] of [
      [undefined, "page"],
      [1, "collection-item"],
    ] as const) {
      const f = await fixture("Folder/Note.md", false, { schemaColumns });
      try {
        await act(async () => {
          (actionsProps.onDeletePage as (page: Page) => void)(
            page("Folder/Note.md"),
          );
          await settle();
        });
        expect(
          f.dom.window.document
            .querySelector("[data-delete]")
            ?.getAttribute("data-delete-kind"),
        ).toBe(kind);
        expect((deleteDialogProps.confirmation as { name: string }).name).toBe(
          "Folder/Note.md",
        );
        expect(
          f.calls.find(({ command }) => command === "get_backlinks")?.args
            .targetPath,
        ).toBe("Folder/Note.md");
      } finally {
        await f.cleanup();
      }
    }
  });

  test("a full folder Page with an App has the menu and delete dialog of an App", async () => {
    const f = await fixture("Board/README.md", true);
    try {
      expect(actionsProps.menuKind).toEqual({ kind: "app" });
      await act(async () => {
        (actionsProps.onDeletePage as (page: Page) => void)(
          page("Board/README.md"),
        );
        await settle();
      });
      expect(
        f.dom.window.document
          .querySelector("[data-delete]")
          ?.getAttribute("data-delete-kind"),
      ).toBe("app");
    } finally {
      await f.cleanup();
    }
  });

  test("full Page delete, duplicate and conversions keep their tree and navigation effects", async () => {
    const f = await fixture("Note.md");
    const doc = f.dom.window.document;
    const editor = () =>
      doc.querySelector("[data-editor]")?.getAttribute("data-editor");
    try {
      await act(async () => {
        (actionsProps.onDeletePage as (page: Page) => void)(page("Note.md"));
        await settle();
      });
      expect(
        doc.querySelector("[data-delete]")?.getAttribute("data-delete"),
      ).toBe("Note.md");
      expect(
        doc.querySelector("[data-delete]")?.getAttribute("data-delete-kind"),
      ).toBe("page");
      const before = f.calls.length;
      await act(async () => {
        // The confirm action of the alert dialog also closes it.
        (deleteDialogProps.onConfirm as (page: Page) => void)(page("Note.md"));
        (deleteDialogProps.onCancel as () => void)();
        await settle();
      });
      expect(
        f.calls.find(({ command }) => command === "delete_content")?.args.path,
      ).toBe("Note.md");
      expect(f.treeReloads(before)).toEqual([null]);
      expect(doc.querySelector("[data-delete]")).toBeNull();

      await act(async () => {
        await (actionsProps.onDuplicatePage as (page: Page) => Promise<void>)(
          page("Note.md"),
        );
        await settle();
      });
      expect(editor()).toBe("Note copy.md");

      await act(async () => {
        (actionsProps.onConverted as (page: Page, nested: boolean) => void)(
          page("Leaf.md"),
          false,
        );
        await settle();
      });
      expect(editor()).toBe("Leaf.md");

      await act(async () => {
        (actionsProps.onConverted as (page: Page, nested: boolean) => void)(
          page("Col/README.md"),
          true,
        );
        await settle();
      });
      expect(
        doc.querySelector("[data-selection]")?.getAttribute("data-selection"),
      ).toBe("scope-owner:collection");
    } finally {
      await f.cleanup();
    }
  });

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
