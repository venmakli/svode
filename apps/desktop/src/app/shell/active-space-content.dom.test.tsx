import { expect, test } from "bun:test";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { SpaceInfo } from "@/features/space";
import type {
  ScopeOpenIntent,
  ScopeOwnerKey,
  ScopeOwnerRef,
  ScopeSurfaceContribution,
} from "@/features/scope-surfaces";

if (process.env.SVODE_ACTIVE_CONTENT_TEST !== "1") {
  test("Main content owner selection", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_ACTIVE_CONTENT_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const { mock } = bunTest;
  const spacePath = "/space";
  // The App directory of an HTML file, by its path; others are Documents.
  let htmlApps: Record<string, string> = {};
  let htmlAnswered: Promise<void> = Promise.resolve();
  const htmlQuestions: unknown[] = [];
  let tree: unknown[] = [];
  // An unloaded root tree has no entry in the store yet.
  let treeLoaded = true;
  let degradedRoot = false;
  const renders: string[] = [];
  const describe = (owner: ScopeOwnerRef) =>
    `${owner.identityKind}:${owner.readmePath}:${owner.capabilities.join(",")}`;
  const realSpace = await import("@/features/space");
  const useWindowSpace = realSpace.useSpace;
  let liveWindow = false;
  mock.module("@/features/space", () => ({
    ...realSpace,
    useSpace: () => {
      const state = useWindowSpace();
      if (liveWindow) return state;
      return {
        fileTrees: treeLoaded ? { root: tree } : {},
        rootSpaces: [
          {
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
            ...(degradedRoot ? { configUnreadable: { kind: "notJson" } } : {}),
          },
        ],
        spaces: [],
        activeRootId: "root",
        activeRootDegradedRoute: degradedRoot,
        activeRootPath: spacePath,
      };
    },
  }));
  const realSpaceShell = await import("@/features/space/app-shell");
  mock.module("@/features/space/app-shell", () => ({
    ...realSpaceShell,
    EmptyProjectState: () => <div data-empty />,
  }));
  // Mounts of the owner surface: a retarget must keep the mounted one.
  let scopeMounts = 0;
  // Renders the tabs of the owner surface through the real host.
  let hostTabs = false;
  // The README of the owner surface keeps unsaved work its folder took away.
  let scopeKeepsWork = false;
  const tabContributions: ScopeSurfaceContribution[] = [
    {
      id: "readme",
      label: "Readme",
      order: 0,
      presentations: ["full"],
      appliesTo: () => true,
      icon: () => null,
      render: () => <div data-readme />,
    },
    {
      id: "app",
      label: "App",
      order: 1,
      presentations: ["full"],
      appliesTo: (owner) => owner.capabilities.includes("app"),
      icon: () => null,
      render: () => <div data-app />,
    },
  ];
  mock.module("./scope-surface-page", () => ({
    ScopeSurfacePage: ({
      owner,
      previousOwnerKey,
      sessionKey,
      openIntent,
      openRequestKey,
      onPageGone,
      ownerGone,
    }: {
      owner: ScopeOwnerRef;
      previousOwnerKey?: ScopeOwnerKey;
      sessionKey?: string | number;
      openIntent?: ScopeOpenIntent;
      openRequestKey?: number;
      onPageGone?: () => void;
      ownerGone?: boolean;
    }) => {
      renders.push(`scope:${describe(owner)}`);
      useEffect(() => {
        scopeMounts += 1;
      }, []);
      // The surface closes an owner whose folder is gone unless its README
      // keeps unsaved work open; that choice is the Page detail's.
      useEffect(() => {
        if (ownerGone && !scopeKeepsWork) onPageGone?.();
      }, [ownerGone, onPageGone]);
      return (
        <div
          data-scope-owner={describe(owner)}
          data-project={owner.projectPath}
          data-space={owner.spacePath}
          data-previous-owner-key={previousOwnerKey ?? ""}
          data-session-key={sessionKey ?? ""}
          data-open-request-key={openRequestKey ?? ""}
          data-open-intent={openIntent?.kind ?? ""}
        >
          {hostTabs ? (
            <ScopeSurfaceHost
              owner={owner}
              presentation="full"
              contributions={tabContributions}
              header={null}
              openIntent={openIntent}
              openRequestKey={openRequestKey}
              previousOwnerKey={previousOwnerKey}
              sessionKey={sessionKey}
            />
          ) : null}
        </div>
      );
    },
  }));
  mock.module("./page-scope-surface", () => ({
    PageScopeSurface: ({ owner }: { owner: ScopeOwnerRef }) => {
      renders.push(`page:${describe(owner)}`);
      return <div data-page-owner={describe(owner)} />;
    },
  }));
  mock.module("@/features/artifact/app-shell", () => ({
    // A Page renders its surface; a document or media file hands its top
    // bar elements to the main header.
    ArtifactSurface: ({
      request,
      renderPageSurface,
      renderMainHeader,
    }: {
      request: { intent: { target: { path: string; semanticHint?: unknown } } };
      renderPageSurface: (layout: {
        header: () => ReactNode;
        children: ReactNode;
      }) => ReactNode;
      renderMainHeader: (header: object) => ReactNode;
    }) => (
      <div data-artifact={request.intent.target.path}>
        {request.intent.target.semanticHint
          ? renderPageSurface({ header: () => null, children: null })
          : renderMainHeader({})}
      </div>
    ),
  }));
  const { ScopeSurfaceHost, useScopeSurfaceStore } =
    await import("@/features/scope-surfaces");
  const { ActiveSpaceContent } = await import("./active-space-content");
  const { useMainHeaderContribution } =
    await import("./main-header-contribution");
  const {
    openArtifact,
    openScopeOwner,
    closeActiveContent,
    getActiveContentSelection,
    registerActiveContentDeactivation,
    retargetActiveContent,
    retargetActiveContentInside,
    retargetActiveOwnerInside,
  } = await import("@/features/artifact");

  async function fixture(
    facts: (path: string) => unknown,
    answered: Promise<void> = Promise.resolve(),
  ) {
    const dom = new JSDOM("<!doctype html><div id=app></div>", {
      pretendToBeVisual: true,
      url: "http://localhost/",
    });
    const restore = installDomGlobals(dom);
    renders.length = 0;
    treeLoaded = true;
    // A non-empty project whose loaded tree does not hold the target.
    tree = [
      {
        name: "Other.md",
        path: "Other.md",
        title: "Other",
        icon: null,
        has_changes: false,
        has_schema: false,
        kind: "page",
        children: [],
      },
    ];
    let reads = 0;
    mockNativeIpc(
      async (command, args) => {
        if (command === "content_source_html_app_directory") {
          htmlQuestions.push(args);
          await htmlAnswered;
          const { targetPath } = args as { targetPath: string };
          return htmlApps[targetPath] ?? null;
        }
        if (command !== "get_scope_owner_facts")
          throw new Error(`Unexpected IPC: ${command}`);
        reads += 1;
        await answered;
        return facts(String((args as { path: string }).path));
      },
      { shouldMockEvents: true },
    );
    closeActiveContent();
    const root = createRoot(dom.window.document.getElementById("app")!);
    const query = (selector: string) =>
      dom.window.document.querySelector(selector);
    return {
      query,
      reads: () => reads,
      render: async (extra?: ReactNode) => {
        await act(async () =>
          root.render(
            <>
              <ActiveSpaceContent />
              {extra}
            </>,
          ),
        );
      },
      settle: async () => {
        await act(async () => {
          await new Promise((resolve) => setTimeout(resolve, 0));
          await new Promise((resolve) => setTimeout(resolve, 0));
        });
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

  function openPage(path: string) {
    openArtifact({
      spaceId: "root",
      path,
      sourceShape: /readme\.md$/i.test(path) ? "directory" : "file",
      semanticHint: { kind: "page" },
    });
  }

  test("a Page known to the sidebar opens with its capabilities before the resolver answers", async () => {
    let answer!: () => void;
    const f = await fixture(
      () => ({
        identity: "pageDirectory",
        ownerPath: "Docs",
        contentPath: "Docs/README.md",
        hasApp: true,
      }),
      new Promise<void>((resolve) => {
        answer = resolve;
      }),
    );
    try {
      tree = [
        {
          name: "Docs",
          path: "Docs/README.md",
          title: "Docs",
          icon: null,
          has_changes: false,
          has_schema: false,
          has_app: true,
          kind: "page",
          source_shape: "directory",
          children: [],
        },
      ];
      openPage("Docs/README.md");
      await f.render();
      await f.settle();
      expect(renders[0]).toBe("page:page-directory:Docs/README.md:app");
      await act(async () => answer());
      await f.settle();
      expect(f.reads()).toBe(1);
      expect(
        f.query("[data-page-owner]")?.getAttribute("data-page-owner"),
      ).toBe("page-directory:Docs/README.md:app");
      expect(renders.every((entry) => entry.startsWith("page:"))).toBe(true);
    } finally {
      await f.cleanup();
    }
  });

  test("a Collection README opened outside the loaded tree resolves to the Collection owner, not a Page", async () => {
    const f = await fixture(() => ({
      identity: "collectionDirectory",
      ownerPath: "Deep/tasks",
      contentPath: "Deep/tasks/README.md",
      hasApp: true,
    }));
    try {
      openPage("Deep/tasks/README.md");
      await f.render();
      await f.settle();
      // The README was never shown as a Page while its owner resolved.
      expect(renders.some((entry) => entry.startsWith("page:"))).toBe(false);
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("collection-directory:Deep/tasks/README.md:collection,app");
      expect(f.query("[data-page-owner]")).toBeNull();
    } finally {
      await f.cleanup();
    }
  });

  test("an open Collection whose schema is gone keeps its owner session as the Page it became", async () => {
    let schema = true;
    const f = await fixture(() =>
      schema
        ? {
            identity: "collectionDirectory",
            ownerPath: "tasks",
            contentPath: "tasks/README.md",
            hasApp: false,
          }
        : {
            identity: "pageDirectory",
            ownerPath: "tasks",
            contentPath: "tasks/README.md",
            hasApp: false,
          },
    );
    try {
      openScopeOwner({ kind: "collection", path: "tasks", spaceId: "root" });
      await f.render();
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("collection-directory:tasks/README.md:collection");
      schema = false;
      const { emitNativeTestEvent: emit } =
        await import("@/platform/native/testing");
      await act(async () => {
        await emit("file:deleted", {
          space: spacePath,
          path: "tasks/schema.yaml",
        });
      });
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("page-directory:tasks/README.md:");
      // The owner whose marker is gone is no new opening.
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-open-request-key"),
      ).toBe("");
    } finally {
      await f.cleanup();
    }
  });

  test("a document in main hands the Changes of its one file to the main header", async () => {
    const f = await fixture(() => {
      throw new Error("a document has no owner facts");
    });
    let changes: unknown = undefined;
    function Header() {
      const current = useMainHeaderContribution()?.changes;
      useEffect(() => {
        changes = current;
      });
      return null;
    }
    try {
      openArtifact({
        spaceId: "root",
        path: "Docs/report.pdf",
        sourceShape: "file",
      });
      await f.render(<Header />);
      await f.settle();
      const selection = getActiveContentSelection().selection;
      expect(selection?.kind).toBe("artifact");
      expect(changes).toEqual({
        kind: "page",
        sourceShape: "file",
        spacePath,
        projectPath: spacePath,
        sessionKey:
          selection?.kind === "artifact"
            ? selection.request.sessionKey
            : undefined,
        path: "Docs/report.pdf",
        name: "report.pdf",
      });
      expect(f.reads()).toBe(0);
    } finally {
      await f.cleanup();
    }
  });

  // A project without child Spaces whose root tree is empty or not loaded yet.
  const emptyRootTrees = [
    ["empty", () => (tree = [])],
    ["not loaded", () => (treeLoaded = false)],
  ] as const;

  test("a selected root document or media file shows its surface while the root tree is empty or not loaded", async () => {
    for (const [state, emptyTree] of emptyRootTrees) {
      for (const path of ["notes.docx", "report.pdf", "photo.png"]) {
        const f = await fixture(() => {
          throw new Error("a document has no owner facts");
        });
        try {
          emptyTree();
          openArtifact({ spaceId: "root", path, sourceShape: "file" });
          await f.render();
          await f.settle();
          expect([state, Boolean(f.query("[data-empty]"))]).toEqual([
            state,
            false,
          ]);
          expect(
            f.query("[data-artifact]")?.getAttribute("data-artifact"),
          ).toBe(path);
        } finally {
          await f.cleanup();
        }
      }
    }
  });

  test("a selected Page, Collection and App show their surfaces while the root tree is empty or not loaded", async () => {
    const facts = (path: string) =>
      path === "tasks"
        ? {
            identity: "collectionDirectory",
            ownerPath: "tasks",
            contentPath: "tasks/README.md",
            hasApp: false,
          }
        : path === "tool"
          ? {
              identity: "appDirectory",
              ownerPath: "tool",
              contentPath: "tool/README.md",
              hasApp: true,
            }
          : {
              identity: "pageFile",
              ownerPath: "Note.md",
              contentPath: "Note.md",
              hasApp: false,
            };
    for (const [state, emptyTree] of emptyRootTrees) {
      const f = await fixture(facts);
      try {
        emptyTree();
        openPage("Note.md");
        await f.render();
        await f.settle();
        expect([state, Boolean(f.query("[data-empty]"))]).toEqual([
          state,
          false,
        ]);
        expect(
          f.query("[data-page-owner]")?.getAttribute("data-page-owner"),
        ).toBe("page-file:Note.md:");
        openScopeOwner({ kind: "collection", path: "tasks", spaceId: "root" });
        await f.render();
        await f.settle();
        expect(
          f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
        ).toBe("collection-directory:tasks/README.md:collection");
        openScopeOwner({
          kind: "app-directory",
          path: "tool",
          spaceId: "root",
        });
        await f.render();
        await f.settle();
        expect(
          f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
        ).toBe("app-directory:tool/README.md:app");
        expect(f.query("[data-empty]")).toBeNull();
      } finally {
        await f.cleanup();
      }
    }
  });

  test("a prepared degraded root shows only its fallback alert, not an operational owner", async () => {
    const host = await fixture(() => {
      throw new Error("no owner facts are read");
    });
    degradedRoot = true;
    try {
      await host.render();
      expect(host.query('[role="alert"]')).not.toBeNull();
      expect(host.reads()).toBe(0);
      expect(host.query("[data-empty]")).toBeNull();
    } finally {
      degradedRoot = false;
      await host.cleanup();
    }
  });

  test("a Space home follows this window's project, access and recovery without another selection", async () => {
    const f = await fixture(() => {
      throw new Error("no owner facts are read");
    });
    const m = await import("@/paraglide/messages.js");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const previousLocale = getLocale();
    const { getSpaceSnapshot } = realSpace;
    const project: SpaceInfo = {
      id: "a",
      path: "/a",
      name: "Alpha",
      icon: "",
      description: "",
      hasSpaces: true,
      hasSchema: false,
      lastOpened: null,
      status: "ready",
      lfsState: "n/a",
    };
    const other = { ...project, id: "b", path: "/b", name: "Beta" };
    const child = { ...project, id: "docs", path: "/a/docs", name: "Docs" };
    let listed = project;
    let nested = child;
    const openings: string[] = [];
    mockNativeIpc(
      (command, args) => {
        if (command === "list_projects") return [listed, other];
        if (command === "open_project") {
          const { id } = args as { id: string };
          openings.push(id);
          if (id === other.id) return { kind: "otherWindow" };
          return { kind: "opened", config: project, project };
        }
        if (command === "list_spaces") return [nested];
        if (command === "mcp_set_active_context") return null;
        if (command === "retry_local_home") return null;
        if (
          command === "list_tree_children" ||
          command === "navigation_expanded_paths"
        )
          return [];
        throw new Error(`Unexpected IPC: ${command}`);
      },
      { shouldMockEvents: true },
    );
    const unavailable = () => {
      expect(f.query("[data-scope-owner]")).toBeNull();
      expect(f.query("[data-empty]")).toBeNull();
      expect(f.query("[data-slot=skeleton]")).toBeNull();
      const text = f.query('[role="status"]')?.textContent ?? "";
      expect(text).not.toContain("README");
      return text;
    };
    const shown = (path: string) => {
      const owner = f.query("[data-scope-owner]");
      expect(owner?.getAttribute("data-project")).toBe(project.path);
      expect(owner?.getAttribute("data-space")).toBe(path);
      expect(f.query("[data-readme]")).not.toBeNull();
    };
    const pending = Promise.withResolvers<"ready">();
    const unregister = registerActiveContentDeactivation(() => pending.promise);
    liveWindow = true;
    hostTabs = true;
    try {
      await getSpaceSnapshot().loadRootSpaces();
      openScopeOwner({ kind: "space", spaceId: project.id });
      await f.render();
      expect(f.query("[data-slot=skeleton]")).not.toBeNull();
      expect(f.query("[data-scope-owner]")).toBeNull();
      await act(async () => pending.resolve("ready"));
      unregister();
      for (const locale of ["ru", "en"] as const) {
        await setLocale(locale, { reload: false });
        await f.render();
        expect(unavailable()).toContain(m.scope_home_unavailable());
        expect(unavailable()).toContain(
          locale === "ru" ? "Все проекты" : "All projects",
        );
      }

      await act(async () => {
        expect(await getSpaceSnapshot().openRoot(project.id)).toBe("opened");
      });
      shown(project.path);
      await act(async () => {
        expect(await getSpaceSnapshot().openRoot(other.id)).toBe("otherWindow");
      });
      shown(project.path);

      for (const locale of ["ru", "en"] as const) {
        await setLocale(locale, { reload: false });
        listed = { ...project, status: "missing" };
        await act(async () => getSpaceSnapshot().refreshRootSpaces());
        expect(unavailable()).toContain(m.home_project_missing());
        listed = { ...project, status: "broken" };
        await act(async () => getSpaceSnapshot().refreshRootSpaces());
        expect(unavailable()).toContain(m.home_project_broken());
        listed = { ...listed, projectRestriction: "unverified" };
        await act(async () => getSpaceSnapshot().refreshRootSpaces());
        expect(unavailable()).toContain(m.home_project_unverified());
        listed = project;
        await act(async () => getSpaceSnapshot().retryRootSpaces());
        shown(project.path);
      }
      expect(openings).toEqual(["a", "b"]);
      // The other window's ready catalogue entry is not a child of A.
      await act(async () =>
        openScopeOwner({ kind: "space", spaceId: other.id }),
      );
      expect(unavailable()).toContain(m.scope_home_reopen());
      await act(async () =>
        openScopeOwner({ kind: "space", spaceId: child.id }),
      );
      shown(child.path);
      nested = { ...child, status: "missing" };
      await act(async () => getSpaceSnapshot().loadSpaces(project.path));
      expect(unavailable()).toContain(m.scope_home_clone_space());
      nested = { ...child, status: "broken" };
      await act(async () => getSpaceSnapshot().loadSpaces(project.path));
      expect(unavailable()).toContain(m.scope_home_restore_folder());
      nested = child;
      await act(async () => getSpaceSnapshot().loadSpaces(project.path));
      shown(child.path);
    } finally {
      unregister();
      await setLocale(previousLocale, { reload: false });
      await f.cleanup();
      hostTabs = false;
      liveWindow = false;
    }
  });

  test("only an empty selection shows the empty project state; a Space owner shows its home", async () => {
    for (const [state, emptyTree] of emptyRootTrees) {
      const f = await fixture(() => {
        throw new Error("no owner facts are read");
      });
      try {
        emptyTree();
        await f.render();
        expect([state, Boolean(f.query("[data-empty]"))]).toEqual([
          state,
          true,
        ]);
        openScopeOwner({ kind: "space", spaceId: "root" });
        await f.render();
        await f.settle();
        expect(f.query("[data-empty]")).toBeNull();
        expect(
          f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
        ).toBe("registered-space:README.md:space");
        closeActiveContent();
        await f.render();
        expect(Boolean(f.query("[data-empty]"))).toBe(true);
      } finally {
        await f.cleanup();
      }
    }
  });

  test("an App or Collection retargeted to its new folder keeps its mounted session and hands over its owner key", async () => {
    const f = await fixture((path) =>
      path === "tool" || path === "toolbox"
        ? {
            identity: "appDirectory",
            ownerPath: path,
            contentPath: `${path}/README.md`,
            hasApp: true,
          }
        : {
            identity: "collectionDirectory",
            ownerPath: path,
            contentPath: `${path}/README.md`,
            hasApp: false,
          },
    );
    const scope = () => f.query("[data-scope-owner]");
    try {
      for (const [kind, from, to, owner] of [
        [
          "app-directory",
          "tool",
          "toolbox",
          "app-directory:toolbox/README.md:app",
        ],
        [
          "collection",
          "tasks",
          "archive/tasks",
          "collection-directory:archive/tasks/README.md:collection",
        ],
      ] as const) {
        openScopeOwner({ kind, path: from, spaceId: "root" });
        await f.render();
        await f.settle();
        const sessionKey = scope()?.getAttribute("data-session-key");
        const mounts = scopeMounts;
        expect(scope()?.getAttribute("data-previous-owner-key")).toBe("");

        await act(async () => retargetActiveContent(from, to, "root"));
        await f.render();
        await f.settle();
        expect(scope()?.getAttribute("data-scope-owner")).toBe(owner);
        expect(scope()?.getAttribute("data-previous-owner-key")).toBe(
          `${kind === "collection" ? "collection" : "app"}:root:${from}`,
        );
        expect(scope()?.getAttribute("data-session-key")).toBe(sessionKey!);
        expect(scopeMounts).toBe(mounts);
      }
    } finally {
      await f.cleanup();
    }
  });

  test("an App or Collection inside a folder moved here keeps its mounted session and hands over its owner key, opened as an owner or as its README", async () => {
    const f = await fixture((path) => {
      const ownerPath = path.replace(/\/README\.md$/, "");
      return {
        identity: ownerPath.endsWith("kit")
          ? "appDirectory"
          : "collectionDirectory",
        ownerPath,
        contentPath: `${ownerPath}/README.md`,
        hasApp: ownerPath.endsWith("kit"),
      };
    });
    const scope = () => f.query("[data-scope-owner]");
    try {
      for (const [open, from, to, owner, previous] of [
        [
          () =>
            openScopeOwner({
              kind: "app-directory",
              path: "docs/kit",
              spaceId: "root",
            }),
          "docs",
          "notes",
          "app-directory:notes/kit/README.md:app",
          "app:root:docs/kit",
        ],
        [
          () =>
            openScopeOwner({
              kind: "collection",
              path: "docs/sub/tasks/README.md",
              spaceId: "root",
            }),
          "docs/README.md",
          "archive/docs/README.md",
          "collection-directory:archive/docs/sub/tasks/README.md:collection",
          "collection:root:docs/sub/tasks",
        ],
        [
          // An App with README opens from the sidebar as its README.
          () => openPage("docs/kit/README.md"),
          "docs",
          "notes",
          "app-directory:notes/kit/README.md:app",
          "app:root:docs/kit",
        ],
      ] as const) {
        open();
        await f.render();
        await f.settle();
        const sessionKey = scope()?.getAttribute("data-session-key");
        const mounts = scopeMounts;

        await act(async () => {
          // A README of an owner opened as a Page moves as a Page does.
          retargetActiveOwnerInside(from, to, "root");
          retargetActiveContentInside(
            from.replace(/\/README\.md$/, ""),
            to.replace(/\/README\.md$/, ""),
            "root",
          );
        });
        await f.render();
        await f.settle();
        expect(scope()?.getAttribute("data-scope-owner")).toBe(owner);
        expect(scope()?.getAttribute("data-previous-owner-key")).toBe(previous);
        expect(scope()?.getAttribute("data-session-key")).toBe(sessionKey!);
        expect(scopeMounts).toBe(mounts);
      }
    } finally {
      await f.cleanup();
    }
  });

  test("an App or Collection whose folder is gone closes; a Collection that lost only its README and a Page stay to their own rules", async () => {
    const gone = new Set<string>();
    const f = await fixture((path) => {
      // Svode's `file_not_found` arrives as its bare message.
      if (gone.has(path)) throw `File not found: ${path}`;
      if (path === "kit/README.md")
        return {
          identity: "appDirectory",
          ownerPath: "kit",
          contentPath: "kit/README.md",
          hasApp: true,
        };
      if (path === "tool")
        return {
          identity: "appDirectory",
          ownerPath: "tool",
          contentPath: "tool/README.md",
          hasApp: true,
        };
      if (path === "Note.md")
        return {
          identity: "pageFile",
          ownerPath: "Note.md",
          contentPath: "Note.md",
          hasApp: false,
        };
      const ownerPath = path.replace(/\/README\.md$/, "");
      return {
        identity: "collectionDirectory",
        ownerPath,
        contentPath: `${ownerPath}/README.md`,
        hasApp: false,
      };
    });
    const { emitNativeTestEvent: emit } =
      await import("@/platform/native/testing");
    const vanish = async (path: string, eventPath = path) => {
      gone.add(path);
      await act(async () => {
        await emit("file:deleted", { space: spacePath, path: eventPath });
      });
      await f.settle();
      await f.settle();
    };
    try {
      for (const [kind, path] of [
        ["app-directory", "tool"],
        ["collection", "tasks"],
      ] as const) {
        openScopeOwner({ kind, path, spaceId: "root" });
        await f.render();
        await f.settle();
        expect(Boolean(f.query("[data-scope-owner]"))).toBe(true);
        await vanish(path);
        expect(getActiveContentSelection().selection).toBeNull();
      }

      // The surface of an owner whose README keeps unsaved work the folder
      // took away stays open in the gone state (DF-269 R3).
      scopeKeepsWork = true;
      openScopeOwner({ kind: "collection", path: "drafts", spaceId: "root" });
      await f.render();
      await f.settle();
      await vanish("drafts");
      expect(getActiveContentSelection().selection === null).toBe(false);
      scopeKeepsWork = false;
      closeActiveContent();

      // Only the README of a Collection is deleted: the Collection stays.
      openPage("notes/README.md");
      await f.render();
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("collection-directory:notes/README.md:collection");
      await act(async () => {
        await emit("file:deleted", {
          space: spacePath,
          path: "notes/README.md",
        });
      });
      await f.settle();
      expect(getActiveContentSelection().selection === null).toBe(false);
      // The folder with its README is gone.
      await vanish("notes/README.md");
      expect(getActiveContentSelection().selection).toBeNull();

      // An App with README opened from the sidebar as its README.
      openPage("kit/README.md");
      await f.render();
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("app-directory:kit/README.md:app");
      await vanish("kit/README.md", "kit");
      expect(getActiveContentSelection().selection).toBeNull();

      // A Page that vanished closes by its own rule, not by the resolver.
      openPage("Note.md");
      await f.render();
      await f.settle();
      await vanish("Note.md");
      expect(getActiveContentSelection().selection === null).toBe(false);
    } finally {
      scopeKeepsWork = false;
      await f.cleanup();
    }
  });

  const selectedOwner = () => {
    const selection = getActiveContentSelection().selection;
    return selection?.kind === "scope-owner" ? selection.request.owner : null;
  };
  const selectedIntent = () => {
    const selection = getActiveContentSelection().selection;
    return selection?.kind === "scope-owner" ? selection.request.intent : null;
  };

  test("a neutral opening of an HTML file of an App opens the App; other HTML files open as Documents", async () => {
    let answer!: () => void;
    htmlAnswered = new Promise<void>((resolve) => {
      answer = resolve;
    });
    htmlApps = { "tools/dash/public/index.html": "tools/dash" };
    htmlQuestions.length = 0;
    const f = await fixture((path) =>
      path === "tools/dash"
        ? {
            identity: "appDirectory",
            ownerPath: "tools/dash",
            contentPath: "tools/dash/README.md",
            hasApp: true,
          }
        : null,
    );
    try {
      openArtifact({
        spaceId: "root",
        path: "tools/dash/public/index.html",
        sourceShape: "file",
      });
      await f.render();
      await f.settle();
      // Until the answer the main area loads: no Document, no serving.
      expect(f.query("[data-artifact]")).toBeNull();
      expect(f.query("[data-scope-owner]")).toBeNull();
      expect(htmlQuestions).toEqual([
        {
          projectPath: spacePath,
          spaceId: null,
          targetPath: "tools/dash/public/index.html",
        },
      ]);
      await act(async () => answer());
      await f.settle();
      expect(selectedOwner()).toEqual({
        kind: "app-directory",
        path: "tools/dash",
        spaceId: "root",
      });
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("app-directory:tools/dash/README.md:app");
      expect(f.query("[data-artifact]")).toBeNull();

      openArtifact({
        spaceId: "root",
        path: "reports/report.html",
        sourceShape: "file",
      });
      await f.render();
      await f.settle();
      expect(f.query("[data-artifact]")?.getAttribute("data-artifact")).toBe(
        "reports/report.html",
      );
      // Other documents do not ask.
      openArtifact({
        spaceId: "root",
        path: "reports/brief.pdf",
        sourceShape: "file",
      });
      await f.render();
      await f.settle();
      expect(htmlQuestions.length).toBe(2);
      expect(f.query("[data-artifact]")?.getAttribute("data-artifact")).toBe(
        "reports/brief.pdf",
      );
      // A Space that is itself an App opens its home.
      htmlApps = { "index.html": "." };
      openArtifact({
        spaceId: "root",
        path: "index.html",
        sourceShape: "file",
      });
      await f.render();
      await f.settle();
      expect(selectedOwner()).toEqual({ kind: "space", spaceId: "root" });
      // On its App, not on its README.
      expect(selectedIntent()).toEqual({ kind: "target", surfaceId: "app" });
    } finally {
      htmlApps = {};
      htmlAnswered = Promise.resolve();
      await f.cleanup();
    }
  });

  test("an App opened as an App shows its App over a remembered Readme, with a README or without, and keeps its choice as its README comes and goes", async () => {
    let readme = true;
    const f = await fixture((path) =>
      path === "app-demo"
        ? {
            identity: readme ? "pageDirectory" : "appDirectory",
            ownerPath: "app-demo",
            contentPath: "app-demo/README.md",
            hasApp: true,
          }
        : path === "dash"
          ? {
              identity: "appDirectory",
              ownerPath: "dash",
              contentPath: "dash/README.md",
              hasApp: true,
            }
          : null,
    );
    const selectedTab = () =>
      f.query('[role="tab"][aria-selected="true"]')?.textContent;
    const clickTab = async (label: string) => {
      const tab = [
        ...(f.query("[role=tablist]")?.querySelectorAll('[role="tab"]') ?? []),
      ].find((candidate) => candidate.textContent === label)!;
      await act(async () => {
        tab.dispatchEvent(
          new window.MouseEvent("mousedown", { bubbles: true, button: 0 }),
        );
      });
      await f.settle();
    };
    hostTabs = true;
    useScopeSurfaceStore.setState({
      surfaceByOwnerKey: {
        "page:root:app-demo": "readme",
        "app:root:app-demo": "readme",
        "app:root:dash": "readme",
      },
      openRequestKeyByOwnerKey: {},
    });
    try {
      // An App with a README: the Page folder it resolves to opens as an App.
      openScopeOwner({
        kind: "app-directory",
        path: "app-demo",
        spaceId: "root",
      });
      await f.render();
      await f.settle();
      const appDemo = f.query("[data-scope-owner]")!;
      expect(appDemo.getAttribute("data-scope-owner")).toBe(
        "page-directory:app-demo/README.md:app",
      );
      expect(appDemo.getAttribute("data-open-intent")).toBe("default");
      // It gets the request of its opening, not the branch of a gone marker.
      expect(appDemo.getAttribute("data-open-request-key")).toBe(
        String(
          (
            getActiveContentSelection().selection as {
              request: { key: number };
            }
          ).request.key,
        ),
      );
      expect(selectedTab()).toBe("App");

      // A choice inside the open App lasts across a repeated opening and as
      // its README goes and comes back.
      await clickTab("Readme");
      openScopeOwner({
        kind: "app-directory",
        path: "app-demo",
        spaceId: "root",
      });
      await f.render();
      await f.settle();
      expect(selectedTab()).toBe("Readme");
      const mounts = scopeMounts;
      const { emitNativeTestEvent: emit } =
        await import("@/platform/native/testing");
      readme = false;
      await act(async () => {
        await emit("file:deleted", {
          space: spacePath,
          path: "app-demo/README.md",
        });
      });
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("app-directory:app-demo/README.md:app");
      expect(selectedTab()).toBe("Readme");
      readme = true;
      await act(async () => {
        await emit("file:created", {
          space: spacePath,
          path: "app-demo/README.md",
        });
      });
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("page-directory:app-demo/README.md:app");
      expect(selectedTab()).toBe("Readme");
      expect(scopeMounts).toBe(mounts);

      // An App without a README.
      openScopeOwner({ kind: "app-directory", path: "dash", spaceId: "root" });
      await f.render();
      await f.settle();
      expect(
        f.query("[data-scope-owner]")?.getAttribute("data-scope-owner"),
      ).toBe("app-directory:dash/README.md:app");
      expect(selectedTab()).toBe("App");

      // A new opening of the App with a README shows its App again.
      openScopeOwner({
        kind: "app-directory",
        path: "app-demo",
        spaceId: "root",
      });
      await f.render();
      await f.settle();
      expect(selectedTab()).toBe("App");
    } finally {
      hostTabs = false;
      await f.cleanup();
    }
  });

  test("failed facts show the error with Retry instead of a reduced owner", async () => {
    let fail = true;
    const f = await fixture(() => {
      if (fail) throw new Error("facts unavailable");
      return {
        identity: "pageFile",
        ownerPath: "Note.md",
        contentPath: "Note.md",
        hasApp: false,
      };
    });
    try {
      openPage("Note.md");
      await f.render();
      await f.settle();
      expect(f.query("[data-page-owner]")).toBeNull();
      expect(
        f.query('[role="alert"]')?.textContent?.includes("facts unavailable"),
      ).toBe(true);
      fail = false;
      await act(async () =>
        (f.query('[role="alert"] button') as HTMLButtonElement).click(),
      );
      await f.settle();
      expect(f.query('[role="alert"]')).toBeNull();
      expect(
        f.query("[data-page-owner]")?.getAttribute("data-page-owner"),
      ).toBe("page-file:Note.md:");
    } finally {
      await f.cleanup();
    }
  });
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    CustomEvent: dom.window.CustomEvent,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    Node: dom.window.Node,
    document: dom.window.document,
    navigator: dom.window.navigator,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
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
