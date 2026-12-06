import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "bun:test";
import { act, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { Page } from "../model";
import { PAGE_FIELD_TEXT_SAVE_DELAY_MS } from "../model/field-save";
import type { PageDetailContextValue } from "./page-detail-context";

type PageSurfaceSession = ReturnType<
  typeof import("./page-surface-context").usePageSurfaceSession
>;

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((yes) => {
    resolve = yes;
  });
  return { promise, resolve };
}
const turn = () => new Promise((resolve) => setTimeout(resolve, 0));

interface SchemaColumn {
  name: string;
  type: string;
  options?: { name: string; color: string }[];
}

async function harness(
  options: {
    readError?: boolean;
    blocked?: boolean;
    fieldError?: unknown;
    schema?: SchemaColumn[];
    presentation?: "full" | "compact";
    target?: "page" | "readme";
    onPageGone?: () => void;
    renameOnTitle?: boolean;
  } = {},
) {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost/" },
  );
  const restore = installDomGlobals(dom);
  const pages = new Map<string, Page>();
  const calls: string[] = [];
  let createDelay: Promise<void> | null = null;
  let createFailure = false;
  let fieldFailure = false;
  let selectedCover: string | null = null;
  let coverImport:
    | ((input: Record<string, unknown>) => Promise<unknown>)
    | null = null;
  let coverCheck:
    | ((input: Record<string, unknown>) => Promise<unknown>)
    | null = null;
  const fieldInputs: Record<string, unknown>[] = [];
  const sourceInputs: Record<string, unknown>[] = [];
  let partial = false;
  let fieldDelay: Promise<void> | null = null;
  let readDelay: Promise<void> | null = null;
  let readFailure = false;
  let deleteContent: (path: string) => Promise<void> = async () => {};
  let schema = options.schema;
  let context!: PageDetailContextValue;
  let session!: PageSurfaceSession;
  const restores: Record<string, unknown>[] = [];
  let restoreFailure: unknown = null;
  // The owner resolver confirmed the folder of the README owner gone.
  let ownerGone = false;
  const spacePath = `/repo-df090-${Math.random()}`;
  mockNativeIpc(
    async (command, args) => {
      calls.push(command);
      const input = args as Record<string, unknown>;
      if (command === "plugin:dialog|open") return selectedCover;
      if (command === "content_source_issue") {
        sourceInputs.push(input);
        return {
          capabilityToken: `cover-source-${sourceInputs.length}`,
          sourceSpacePath: spacePath,
          sourcePath: input.targetPath,
        };
      }
      if (
        command === "content_source_revoke" ||
        command === "content_source_validate"
      )
        return null;
      if (command === "managed_attachment_import") {
        if (!coverImport) throw new Error("Unexpected cover import");
        return coverImport(input);
      }
      if (command === "check_attachment_import") {
        if (!coverCheck) throw new Error("Unexpected outcome check");
        return coverCheck(input);
      }
      if (command === "repository_access_get")
        return {
          checkedAt: null,
          expiresAt: null,
          generation: 1,
          lastKnownStatus: null,
          reason: options.blocked ? "auth_required" : null,
          repositoryId: spacePath,
          status: options.blocked ? "read_only" : "local",
        };
      if (command === "read_page") {
        if (options.readError || readFailure)
          throw new Error("Invalid frontmatter");
        const page = pages.get(String(input.path));
        if (!page) throw new Error(`File not found: ${input.path}`);
        const snapshot = structuredClone(page);
        if (readDelay) await readDelay;
        return snapshot;
      }
      if (command === "create_page") {
        if (createDelay) await createDelay;
        if (createFailure) throw new Error("Create failed");
        const path = `${input.parentPath}/README.md`;
        if (pages.has(path)) throw new Error("File already exists");
        const page: Page = {
          path,
          body: "",
          meta: {
            title: String(input.title),
            icon: null,
            created: "",
            updated: "",
            extra: {},
          },
        };
        pages.set(path, page);
        if (partial) throw new Error("Post-create failure");
        return structuredClone(page);
      }
      if (command === "update_page_field") {
        fieldInputs.push(input);
        if (fieldDelay) await fieldDelay;
        if (fieldFailure) throw options.fieldError ?? new Error("Save failed");
        const field = String(input.field);
        if (options.renameOnTitle && field === "title") {
          const path = `${String(input.value)}/README.md`;
          const page = pages.get(String(input.filePath)) ?? pages.get(path)!;
          const renamed = {
            ...page,
            path,
            meta: { ...page.meta, title: String(input.value) },
          };
          pages.delete(String(input.filePath));
          pages.set(path, renamed);
          return structuredClone(renamed);
        }
        const page = pages.get(String(input.filePath))!;
        const updated = ["title", "icon", "description", "cover"].includes(
          field,
        )
          ? { ...page, meta: { ...page.meta, [field]: input.value } }
          : {
              ...page,
              meta: {
                ...page.meta,
                extra: { ...page.meta.extra, [field]: input.value },
              },
            };
        pages.set(page.path, updated);
        return structuredClone(updated);
      }
      if (command === "delete_content") {
        await deleteContent(String(input.path));
        return null;
      }
      if (command === "restore_page_file") {
        restores.push(input);
        if (restoreFailure) throw restoreFailure;
        const page = input.page as { body: string; meta: Page["meta"] };
        pages.set(String(input.path), {
          path: String(input.path),
          body: page.body,
          source_version: "restored",
          meta: { ...page.meta, created: "", updated: "" },
        });
        return { write_nonce: "restore-nonce", source_version: "restored" };
      }
      if (command === "get_page_schema")
        return schema ? { schema: { columns: schema, views: [] } } : null;
      if (command === "list_content_tree_children") return [];
      if (command === "navigation_expanded_paths") return [];
      return null;
    },
    { shouldMockEvents: true },
  );
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, scheme: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, scheme) =>
    `${scheme}://localhost/${path}`;
  const { PageDetailProvider, usePageDetailContext } =
    await import("./page-detail-context");
  const { PageSurfaceSessionProvider, usePageSurfaceSession } =
    await import("./page-surface-context");
  const { PageDetailHeader } = await import("../ui/page-detail-header");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { ThemeProvider } = await import("@/components/ui/theme-provider");
  const root = createRoot(dom.window.document.getElementById("app")!);
  function Probe() {
    const detailContext = usePageDetailContext();
    const surfaceSession = usePageSurfaceSession();
    useEffect(() => {
      context = detailContext;
      session = surfaceSession;
    }, [detailContext, surfaceSession]);
    return (
      <PageDetailHeader
        readOnly={options.blocked}
        presentation={options.presentation}
      />
    );
  }
  // The shell keys the session by its opening, which a moved owner keeps.
  async function render(
    ownerPath = "app-only",
    sessionKey = ownerPath,
    documentPath = `${ownerPath}/README.md`,
    remountKey?: string,
  ) {
    await act(async () => {
      root.render(
        <ThemeProvider theme="light" setTheme={() => {}}>
          <TooltipProvider>
            <PageSurfaceSessionProvider
              displayName={ownerPath}
              displayPath={documentPath}
              spacePath={spacePath}
              targetKey={sessionKey}
            >
              <PageDetailProvider
                key={remountKey}
                spacePath={spacePath}
                projectPath={spacePath}
                spaceId="root"
                readmePath={documentPath}
                ownerPath={ownerPath}
                target={options.target}
                onOpenPath={() => {}}
                onPageGone={options.onPageGone}
                ownerGone={ownerGone}
              >
                <Probe />
              </PageDetailProvider>
            </PageSurfaceSessionProvider>
          </TooltipProvider>
        </ThemeProvider>,
      );
      await turn();
      await turn();
    });
  }
  await render();
  return {
    dom,
    pages,
    calls,
    fieldInputs,
    sourceInputs,
    selectCover: (path: string | null) => {
      selectedCover = path;
    },
    onCoverImport: (
      handler: (input: Record<string, unknown>) => Promise<unknown>,
    ) => {
      coverImport = handler;
    },
    onCoverCheck: (
      handler: (input: Record<string, unknown>) => Promise<unknown>,
    ) => {
      coverCheck = handler;
    },
    restores,
    spacePath,
    render,
    failRestore: (value: unknown) => {
      restoreFailure = value;
    },
    /** The owner resolver confirms the owner folder gone, or back. */
    goneOwner: async (value: boolean) => {
      ownerGone = value;
      await render();
    },
    context: () => context,
    session: () => session,
    delay: (value: Promise<void>) => {
      createDelay = value;
    },
    failCreate: (value: boolean) => {
      createFailure = value;
    },
    failField: (value: boolean) => {
      fieldFailure = value;
    },
    partial: () => {
      partial = true;
    },
    delayFields: (value: Promise<void> | null) => {
      fieldDelay = value;
    },
    delayReads: (value: Promise<void> | null) => {
      readDelay = value;
    },
    failReads: (value: boolean) => {
      readFailure = value;
    },
    setSchema: (value: SchemaColumn[]) => {
      schema = value;
    },
    onDeleteContent: (handler: (path: string) => Promise<void>) => {
      deleteContent = handler;
    },
    fileEvent: async (
      path: string,
      event = "file:changed",
      space: string = spacePath,
    ) => {
      const { emitNativeTestEvent: emit } =
        await import("@/platform/native/testing");
      await act(async () => {
        await emit(event, { space, path });
        await turn();
        await turn();
      });
    },
    cleanup: async () => {
      await act(async () => root.unmount());
      // Radix focus scopes dispatch their unmount event on the next turn.
      await turn();
      clearNativeMocks();
      restore();
      dom.window.close();
    },
  };
}

test("missing header keeps the same description control and focus through shared creation", async () => {
  const view = await harness();
  try {
    expect(view.context().status).toBe("missing");
    expect(view.pages.size).toBe(0);
    const add = [...view.dom.window.document.querySelectorAll("button")].find(
      (node) => node.textContent?.toLowerCase().includes("add description"),
    )!;
    expect(Boolean(add)).toBe(true);
    await act(async () => {
      add.click();
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    const input = view.dom.window.document.querySelector("textarea")!;
    expect(view.dom.window.document.activeElement).toBe(input);
    expect(view.pages.size).toBe(0);
    const delay = deferred<void>();
    view.delay(delay.promise);
    let writes!: Promise<unknown>;
    await act(async () => {
      writes = Promise.all([
        view.context().updateField("description", "a"),
        view.context().updateField("description", "latest"),
        view.context().updateField("icon", "🚀"),
        view.context().createReadme(),
      ]);
      await turn();
    });
    let navigated = false;
    let navigation!: Promise<boolean>;
    await act(async () => {
      navigation = view
        .session()
        .prepareForNavigation()
        .then((value) => {
          navigated = value;
          return value;
        });
      await turn();
    });
    expect(navigated).toBe(false);
    await act(async () => {
      delay.resolve();
      await writes;
      await navigation;
    });
    expect(view.calls.filter((call) => call === "create_page").length).toBe(1);
    assert.equal(view.pages.get("app-only/README.md")?.meta.title, "app only");
    assert.equal(view.pages.get("app-only/README.md")?.meta.icon, "🚀");
    assert.equal(
      view.pages.get("app-only/README.md")?.meta.description,
      "latest",
    );
    expect(view.dom.window.document.querySelector("textarea")).toBe(input);
    expect(view.dom.window.document.activeElement).toBe(input);
    expect(navigated).toBe(true);
  } finally {
    await view.cleanup();
  }
}, 30_000);

test("external README is reconciled without overwriting body or unrelated metadata", async () => {
  const view = await harness();
  try {
    const external: Page = {
      path: "app-only/README.md",
      body: "External body",
      meta: {
        title: "External title",
        icon: "🌿",
        created: "",
        updated: "",
        extra: { custom: 4 },
      },
    };
    view.pages.set(external.path, external);
    await act(async () => {
      await view.context().updateField("description", "Mine", { flush: true });
    });
    expect(view.calls.includes("create_page")).toBe(false);
    expect(view.pages.get(external.path)).toEqual({
      ...external,
      meta: { ...external.meta, description: "Mine" },
    });
  } finally {
    await view.cleanup();
  }
});

test("README appearing during pending creation is reread after conflict", async () => {
  const view = await harness();
  try {
    const delay = deferred<void>();
    view.delay(delay.promise);
    let write!: Promise<void>;
    await act(async () => {
      write = view.context().updateField("icon", "🚀");
      await turn();
    });
    const external: Page = {
      path: "app-only/README.md",
      body: "Keep external body",
      meta: {
        title: "External",
        description: "Keep description",
        icon: null,
        created: "",
        updated: "",
        extra: {},
      },
    };
    view.pages.set(external.path, external);
    await act(async () => {
      delay.resolve();
      await write;
    });
    expect(view.pages.get(external.path)).toEqual({
      ...external,
      meta: { ...external.meta, icon: "🚀" },
    });
    expect(view.calls.filter((call) => call === "create_page").length).toBe(1);
  } finally {
    await view.cleanup();
  }
});

test("create and field failures retain drafts and session retry recovers partial success", async () => {
  const view = await harness();
  try {
    view.failCreate(true);
    await act(async () => {
      await assert.rejects(
        view.context().updateField("icon", "🚀"),
        new RegExp("Create failed"),
      );
    });
    expect(view.context().status).toBe("missing");
    expect(view.context().metadataDrafts.get("icon")?.value).toBe("🚀");
    await act(async () => {
      expect(await view.session().prepareForNavigation()).toBe(false);
    });
    view.failCreate(false);
    view.partial();
    view.failField(true);
    await act(async () => {
      await assert.rejects(
        view.context().retryWrites(),
        new RegExp("Save failed"),
      );
    });
    expect(view.pages.size).toBe(1);
    expect(view.context().status).toBe("ready");
    view.failField(false);
    await act(async () => {
      await view.session().retryPersistence();
    });
    expect(view.pages.get("app-only/README.md")?.meta.icon).toBe("🚀");
    expect(view.calls.filter((call) => call === "create_page").length).toBe(2);
    await act(async () => {
      expect(await view.session().prepareForNavigation()).toBe(true);
    });
  } finally {
    await view.cleanup();
  }
});

test("a property draft whose save failed stays visible with a user-facing error", async () => {
  const view = await harness({
    fieldError: { kind: "unexpected", detail: "not a string" },
    schema: [{ name: "Status", type: "text" }],
  });
  try {
    view.pages.set("app-only/README.md", {
      path: "app-only/README.md",
      body: "",
      meta: {
        title: "App only",
        icon: null,
        created: "",
        updated: "",
        extra: { Status: "Todo" },
      },
    });
    await view.render();
    await act(async () => {
      await turn();
      await turn();
    });
    view.failField(true);
    await act(async () => {
      await view
        .context()
        .updateField("Status", "Done")
        .catch(() => undefined);
      await turn();
    });
    const document = view.dom.window.document;
    const text = document.body.textContent ?? "";
    expect(Boolean(propertyControl(view.dom, "Done"))).toBe(true);
    expect(text.includes("[object Object]")).toBe(false);
    expect(
      document
        .querySelector("[data-page-save-block=write]")
        ?.getAttribute("aria-label"),
    ).toBe("Not saved: Couldn't write the changes — the draft stays open.");
    expect(document.querySelector("[data-slot=alert]")).toBeNull();
  } finally {
    await view.cleanup();
  }
});

test("read errors and blocked access cannot create; stale creation cannot adopt another target", async () => {
  for (const options of [{ readError: true }, { blocked: true }]) {
    const view = await harness(options);
    try {
      await act(async () => {
        await assert.rejects(
          view.context().updateField("icon", "🚀"),
          new RegExp("not editable"),
        );
      });
      expect(view.calls.includes("create_page")).toBe(false);
    } finally {
      await view.cleanup();
    }
  }
  const view = await harness();
  try {
    const delay = deferred<void>();
    view.delay(delay.promise);
    let write!: Promise<unknown>;
    await act(async () => {
      write = view
        .context()
        .updateField("icon", "🚀")
        .catch((error: unknown) => error);
      await turn();
    });
    await view.render("other");
    await act(async () => {
      delay.resolve();
      await write;
    });
    expect(view.context().readmePath).toBe("other/README.md");
    expect(view.context().page).toBeNull();
    expect(view.calls.includes("update_page_field")).toBe(false);
  } finally {
    await view.cleanup();
  }
});

const README = "app-only/README.md";

function readmePage(
  meta: Partial<Page["meta"]> = {},
  body = "Local body",
): Page {
  return {
    path: README,
    body,
    source_version: "v1",
    meta: {
      title: "App only",
      icon: null,
      description: "Before",
      created: "2026-09-20T10:00:00Z",
      updated: "2026-09-20T10:00:00Z",
      extra: { Status: "Todo" },
      ...meta,
    },
  };
}

async function readyHarness(
  options: Parameters<typeof harness>[0] = {},
  page = readmePage(),
) {
  const view = await harness({
    schema: [{ name: "Status", type: "text" }],
    ...options,
  });
  view.pages.set(README, page);
  await act(async () => {
    await view.context().reload();
    await turn();
  });
  expect(view.context().status).toBe("ready");
  return view;
}

/** The control of a property that shows `text`: its field or its trigger. */
function propertyControl(dom: JSDOM, text: string) {
  for (const editor of dom.window.document.querySelectorAll(
    "[data-collection-property-editor]",
  )) {
    const field = editor.querySelector(
      "input, textarea",
    ) as HTMLInputElement | null;
    if (field?.value === text) return field;
    const trigger = [...editor.querySelectorAll('[role="button"]')].find(
      (node) => node.textContent === text,
    );
    if (trigger) return trigger as HTMLElement;
  }
  return undefined;
}

function inputWithValue(dom: JSDOM, value: string) {
  return [...dom.window.document.querySelectorAll("input, textarea")].find(
    (node) => (node as HTMLInputElement).value === value,
  ) as HTMLInputElement | undefined;
}

for (const presentation of ["full", "compact"] as const) {
  test(`${presentation} Page detail shows another writer's metadata and schema in place`, async () => {
    const view = await readyHarness({ presentation });
    try {
      const reads = () =>
        view.calls.filter((call) => call === "read_page").length;
      const readsBefore = reads();
      view.pages.set(
        README,
        readmePage(
          {
            title: "External title",
            icon: "🌿",
            description: "External description",
            updated: "2026-09-28T10:00:00Z",
            extra: { Status: "Done" },
          },
          "External body",
        ),
      );
      await view.fileEvent("app-only/Other.md");
      await view.fileEvent(README, "file:changed", "/another-space");
      expect(reads()).toBe(readsBefore);

      await view.fileEvent(README);
      expect(reads()).toBe(readsBefore + 1);
      expect(view.context().status).toBe("ready");
      const shown = view.context().page!;
      expect(shown.meta.title).toBe("External title");
      expect(shown.meta.icon).toBe("🌿");
      expect(shown.meta.updated).toBe("2026-09-28T10:00:00Z");
      expect(shown.body).toBe("Local body");
      expect(Boolean(inputWithValue(view.dom, "External title"))).toBe(true);
      expect(Boolean(inputWithValue(view.dom, "External description"))).toBe(
        true,
      );
      expect(Boolean(propertyControl(view.dom, "Done"))).toBe(true);
      expect(propertyControl(view.dom, "Todo")).toBe(undefined);

      view.setSchema([
        { name: "Status", type: "text" },
        { name: "Priority", type: "text" },
      ]);
      await view.fileEvent("app-only/schema.yaml");
      expect(
        view
          .context()
          .schemaResult?.schema.columns.map((column) => column.name),
      ).toEqual(["Status", "Priority"]);
      expect(
        view.dom.window.document.body.textContent?.includes("Priority"),
      ).toBe(true);
      expect(view.context().status).toBe("ready");
    } finally {
      await view.cleanup();
    }
  });
}

for (const target of ["readme", "page"] as const) {
  test(`${target} header shows the date of a replaced file and of a file changed while closed`, async () => {
    const shownDate = (view: Awaited<ReturnType<typeof readyHarness>>) =>
      view.dom.window.document.querySelector("time")?.getAttribute("datetime");
    const view = await readyHarness({ target });
    try {
      expect(shownDate(view)).toBe("2026-09-20T10:00:00Z");
      view.pages.set(
        README,
        readmePage({ updated: "2026-10-12T11:11:00Z" }, "Replaced body"),
      );
      await view.fileEvent(README, "file:created");
      expect(view.context().page?.meta.updated).toBe("2026-10-12T11:11:00Z");
      expect(shownDate(view)).toBe("2026-10-12T11:11:00Z");
    } finally {
      await view.cleanup();
    }

    const reopened = await readyHarness(
      { target },
      readmePage({ updated: "2026-10-12T12:29:00Z" }, "Agent body"),
    );
    try {
      expect(shownDate(reopened)).toBe("2026-10-12T12:29:00Z");
      expect(reopened.context().page?.body).toBe("Agent body");
    } finally {
      await reopened.cleanup();
    }
  });
}

test("a field saved during a refresh keeps its value and its echo changes nothing", async () => {
  const view = await readyHarness();
  try {
    const save = deferred<void>();
    view.delayFields(save.promise);
    let write!: Promise<void>;
    await act(async () => {
      write = view.context().updateField("Status", "Mine", { flush: true });
      await turn();
    });
    view.pages.set(
      README,
      readmePage({ description: "External", extra: { Status: "Theirs" } }),
    );
    const read = deferred<void>();
    view.delayReads(read.promise);
    await view.fileEvent(README);
    view.delayFields(null);
    await act(async () => {
      save.resolve();
      await write;
    });
    expect(view.context().metadataDrafts.size).toBe(0);
    await act(async () => {
      read.resolve();
      await turn();
      await turn();
    });
    view.delayReads(null);
    expect(view.context().page?.meta.extra.Status).toBe("Mine");
    expect(view.context().page?.meta.description).toBe("External");
    expect(Boolean(propertyControl(view.dom, "Mine"))).toBe(true);

    const shown = view.context().page;
    await view.fileEvent(README);
    expect(view.context().page).toBe(shown);
    expect(view.pages.get(README)?.meta.extra.Status).toBe("Mine");
  } finally {
    await view.cleanup();
  }
});

test("a property edited in the panel is written as a field of the Page, as a cell writes it", async () => {
  const view = await readyHarness({
    schema: [
      { name: "Status", type: "text" },
      {
        name: "Tags",
        type: "multi_select",
        options: [{ name: "red", color: "red" }],
      },
    ],
  });
  try {
    const input = propertyControl(view.dom, "Todo") as HTMLInputElement;
    await act(async () => {
      input.focus();
      Object.getOwnPropertyDescriptor(
        view.dom.window.HTMLInputElement.prototype,
        "value",
      )!.set!.call(input, "Doing");
      input.dispatchEvent(
        new view.dom.window.Event("input", { bubbles: true }),
      );
      const propertyChange = new view.dom.window.Event("propertychange", {
        bubbles: true,
      });
      Object.defineProperty(propertyChange, "propertyName", { value: "value" });
      input.dispatchEvent(propertyChange);
      await turn();
    });
    const writesBefore = view.calls.filter(
      (call) => call === "update_page_field",
    ).length;
    await act(async () => {
      input.dispatchEvent(
        new view.dom.window.KeyboardEvent("keydown", {
          key: "Enter",
          bubbles: true,
        }),
      );
      await turn();
      // A text property keeps the debounced save policy of its cell.
      await new Promise((resolve) =>
        setTimeout(resolve, PAGE_FIELD_TEXT_SAVE_DELAY_MS + 50),
      );
      await turn();
    });
    expect(
      view.calls.filter((call) => call === "update_page_field").length,
    ).toBe(writesBefore + 1);
    expect(view.pages.get(README)?.meta.extra.Status).toBe("Doing");
    expect(view.context().page?.meta.extra.Status).toBe("Doing");
    expect(view.context().metadataDrafts.size).toBe(0);
  } finally {
    await view.cleanup();
  }
});

test("a refresh keeps focus, the typed value and an open property popover", async () => {
  const view = await readyHarness({
    schema: [
      { name: "Status", type: "text" },
      {
        name: "Tags",
        type: "multi_select",
        options: [
          { name: "red", color: "red" },
          { name: "blue", color: "blue" },
        ],
      },
    ],
  });
  try {
    await act(async () => {
      propertyControl(view.dom, "Todo")!.click();
      await turn();
    });
    const input = inputWithValue(view.dom, "Todo")!;
    await act(async () => {
      input.focus();
      const setValue = Object.getOwnPropertyDescriptor(
        view.dom.window.HTMLInputElement.prototype,
        "value",
      )!.set!;
      setValue.call(input, "Typing");
      input.dispatchEvent(
        new view.dom.window.Event("input", { bubbles: true }),
      );
      const propertyChange = new view.dom.window.Event("propertychange", {
        bubbles: true,
      });
      Object.defineProperty(propertyChange, "propertyName", { value: "value" });
      input.dispatchEvent(propertyChange);
      await turn();
    });
    view.pages.set(
      README,
      readmePage({ description: "External", extra: { Status: "Todo" } }),
    );
    await view.fileEvent(README);
    expect(Boolean(inputWithValue(view.dom, "External"))).toBe(true);
    expect(view.dom.window.document.activeElement).toBe(input);
    expect(input.value).toBe("Typing");

    await act(async () => {
      input.blur();
      await turn();
      await turn();
    });
    await act(async () => {
      propertyControl(view.dom, m.property_empty())!.click();
      await turn();
    });
    // The trigger state does not depend on the portal, which a Radix module
    // loaded before these DOM globals never mounts.
    const popover = () =>
      view.dom.window.document.querySelector(
        '[data-slot="popover-trigger"][data-state="open"]',
      );
    expect(popover() === null).toBe(false);
    view.pages.set(
      README,
      readmePage({ description: "Again", extra: { Status: "Typing" } }),
    );
    await view.fileEvent(README);
    expect(Boolean(inputWithValue(view.dom, "Again"))).toBe(true);
    expect(popover() === null).toBe(false);
  } finally {
    await view.cleanup();
  }
});

test("a late refresh of the previous target is ignored", async () => {
  const view = await readyHarness();
  try {
    view.pages.set("other/README.md", {
      ...readmePage({ title: "Other" }),
      path: "other/README.md",
    });
    view.pages.set(README, readmePage({ title: "Stale" }));
    const read = deferred<void>();
    view.delayReads(read.promise);
    await view.fileEvent(README);
    view.delayReads(null);
    await view.render("other");
    await act(async () => {
      read.resolve();
      await turn();
      await turn();
    });
    expect(view.context().page?.path).toBe("other/README.md");
    expect(view.context().page?.meta.title).toBe("Other");

    const reads = view.calls.filter((call) => call === "read_page").length;
    await view.fileEvent(README);
    expect(view.calls.filter((call) => call === "read_page").length).toBe(
      reads,
    );
  } finally {
    await view.cleanup();
  }
});

for (const [path, event] of [
  [README, "file:changed"],
  [README, "file:deleted"],
  ["app-only", "file:changed"],
] as const) {
  test(`an open Page whose file is gone closes through its host (${event} ${path})`, async () => {
    let gone = 0;
    const view = await readyHarness({
      target: "page",
      onPageGone: () => (gone += 1),
    });
    const toasts = captureToasts();
    try {
      view.pages.delete(README);
      await view.fileEvent(path, event);
      expect(gone).toBe(1);
      await view.fileEvent(README, "file:deleted");
      expect(gone).toBe(1);
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  });
}

test("a transient read error of an existing Page is not a disappearance", async () => {
  let gone = 0;
  const view = await readyHarness({
    target: "page",
    onPageGone: () => (gone += 1),
  });
  const warn = console.warn;
  console.warn = () => {};
  try {
    view.failReads(true);
    await view.fileEvent(README);
    expect(gone).toBe(0);
    expect(view.context().status).toBe("ready");
    expect(view.context().page?.path).toBe(README);
  } finally {
    console.warn = warn;
    await view.cleanup();
  }
});

test("an own title rename is not a disappearance of the Page", async () => {
  let gone = 0;
  const view = await readyHarness({
    target: "page",
    renameOnTitle: true,
    onPageGone: () => (gone += 1),
  });
  try {
    const save = deferred<void>();
    view.delayFields(save.promise);
    let rename!: Promise<void>;
    await act(async () => {
      rename = view.context().updateTitle("Renamed");
      await turn();
    });
    // The watcher reports the old path while the rename is still in flight.
    view.pages.set("Renamed/README.md", {
      ...view.pages.get(README)!,
      path: "Renamed/README.md",
    });
    view.pages.delete(README);
    await view.fileEvent(README);
    view.delayFields(null);
    await act(async () => {
      save.resolve();
      await rename;
      await turn();
      await turn();
    });
    expect(gone).toBe(0);
    expect(view.context().page?.path).toBe("Renamed/README.md");
    expect(view.context().page?.meta.title).toBe("Renamed");
  } finally {
    await view.cleanup();
  }
});

function captureToasts() {
  const shown: { kind: string; message: string; description?: string }[] = [];
  const saved = { error: toast.error, warning: toast.warning };
  const record =
    (kind: string) => (message: unknown, data?: { description?: unknown }) => {
      shown.push({
        kind,
        message: String(message),
        ...(data?.description ? { description: String(data.description) } : {}),
      });
      return 0;
    };
  toast.error = record("error") as typeof toast.error;
  toast.warning = record("warning") as typeof toast.warning;
  return {
    shown,
    restore: () => Object.assign(toast, saved),
  };
}

test("a Page deleted by another writer closes with a warning naming it", async () => {
  let gone = 0;
  const toasts = captureToasts();
  const view = await readyHarness({
    target: "page",
    onPageGone: () => (gone += 1),
  });
  try {
    view.pages.delete(README);
    await view.fileEvent(README, "file:deleted");
    expect(gone).toBe(1);
    expect(toasts.shown).toEqual([
      {
        kind: "warning",
        message: m.page_deleted_externally_title({ title: "App only" }),
        description: m.page_deleted_externally_description(),
      },
    ]);
  } finally {
    toasts.restore();
    await view.cleanup();
  }
});

async function typeHeldDraft(view: Awaited<ReturnType<typeof readyHarness>>) {
  await act(async () => {
    void view
      .context()
      .updateField("description", "Draft")
      .catch(() => undefined);
    await turn();
  });
}

async function pastFieldSaveDelay() {
  await act(async () => {
    await new Promise((resolve) =>
      setTimeout(resolve, PAGE_FIELD_TEXT_SAVE_DELAY_MS + 50),
    );
    for (let step = 0; step < 6; step += 1) await turn();
  });
}

function readCount(view: Awaited<ReturnType<typeof readyHarness>>) {
  return view.calls.filter((call) => call === "read_page").length;
}

/** A Page whose description draft is pending when its file is taken away. */
async function goneHarness(onPageGone: () => void = () => {}) {
  const view = await readyHarness({ target: "page", onPageGone });
  await typeHeldDraft(view);
  view.pages.delete(README);
  await view.fileEvent(README, "file:deleted");
  return view;
}

test("leaving a Page whose file is gone drops its blocked draft without failing on the missing file", async () => {
  const view = await readyHarness({
    target: "page",
    fieldError: `File not found: ${README}`,
  });
  try {
    view.failField(true);
    await typeHeldDraft(view);
    await pastFieldSaveDelay();
    expect(view.context().metadataDrafts.get("description")?.value).toBe(
      "Draft",
    );
    // The file disappears before its Page hears of it, and the user leaves.
    view.pages.delete(README);
    let discarded = false;
    await act(async () => {
      discarded = await view.session().discard();
    });
    expect(discarded).toBe(true);
    expect(view.context().metadataDrafts.size).toBe(0);
  } finally {
    await view.cleanup();
  }
});

for (const blocked of [false, true]) {
  test(`a Page whose file another writer took away keeps its ${blocked ? "blocked" : "pending"} draft open, writes nothing there and leaves without reading the file`, async () => {
    let gone = 0;
    const toasts = captureToasts();
    const view = await readyHarness({
      target: "page",
      fieldError: `File not found: ${README}`,
      onPageGone: () => (gone += 1),
    });
    try {
      if (blocked) view.failField(true);
      await typeHeldDraft(view);
      if (blocked) await pastFieldSaveDelay();
      const fieldWrites = view.calls.filter(
        (call) => call === "update_page_field",
      ).length;
      view.pages.delete(README);
      await view.fileEvent(README, "file:deleted");
      expect(gone).toBe(0);
      expect(view.session().goneState).toEqual({ pending: false, error: null });
      expect(view.context().status).toBe("ready");
      expect(toasts.shown).toEqual([
        {
          kind: "warning",
          message: m.page_gone_kept_title({ title: "App only" }),
          description: m.page_gone_kept_description(),
        },
      ]);
      // The draft's save falls due, and nothing is written at the gone path.
      await pastFieldSaveDelay();
      expect(
        view.calls.filter((call) => call === "update_page_field").length,
      ).toBe(fieldWrites);
      expect(view.context().metadataDrafts.get("description")?.value).toBe(
        "Draft",
      );
      let ready = true;
      await act(async () => {
        ready = await view.session().prepareForNavigation();
      });
      expect(ready).toBe(false);
      // Leaving without saving drops the draft and reads no file.
      const reads = readCount(view);
      let discarded = false;
      await act(async () => {
        discarded = await view.session().discard();
      });
      expect(discarded).toBe(true);
      expect(readCount(view)).toBe(reads);
      expect(view.session().goneState).toBeNull();
      expect(view.context().metadataDrafts.size).toBe(0);
      expect(toasts.shown.length).toBe(1);
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  });
}

test("restoring a gone Page writes its last source with the draft at the same path and saves again", async () => {
  const view = await goneHarness();
  try {
    // An edit made while the file is gone joins the same held work.
    await act(async () => {
      await view
        .context()
        .updateField("icon", "🚀")
        .catch(() => undefined);
      await turn();
    });
    expect(view.calls.includes("update_page_field")).toBe(false);
    await act(async () => {
      await view.session().restoreGoneSource();
      await turn();
    });
    expect(view.restores).toHaveLength(1);
    const restore = view.restores[0]!;
    expect(restore.path).toBe(README);
    // The core writes what a save of this Page would leave.
    expect(restore.page).toEqual({
      body: "Local body",
      meta: {
        title: "App only",
        icon: "🚀",
        description: "Draft",
        cover: null,
        extra: { Status: "Todo" },
      },
      sourceVersion: "v1",
    });
    expect(view.session().goneState).toBeNull();
    expect(view.context().metadataDrafts.size).toBe(0);
    expect(view.context().page?.meta.description).toBe("Draft");
    let ready = false;
    await act(async () => {
      ready = await view.session().prepareForNavigation();
    });
    expect(ready).toBe(true);
    // Saving goes on at the restored path.
    await act(async () => {
      await view.context().updateField("icon", "🌱");
    });
    expect(view.calls.includes("update_page_field")).toBe(true);
    expect(view.pages.get(README)?.meta.icon).toBe("🌱");
  } finally {
    await view.cleanup();
  }
});

test("a restore refused for a taken name names it and keeps the Page with its draft", async () => {
  const view = await goneHarness();
  try {
    view.failRestore({
      kind: "file_already_exists",
      message: `File already exists: ${README}`,
      path: "app-only/readme.md",
    });
    await act(async () => {
      await view.session().restoreGoneSource();
    });
    expect(view.session().goneState).toEqual({
      pending: false,
      error: m.page_name_taken({ name: "readme.md", folder: "app-only" }),
    });
    expect(view.context().metadataDrafts.get("description")?.value).toBe(
      "Draft",
    );
    view.failRestore(null);
    await act(async () => {
      await view.session().restoreGoneSource();
    });
    expect(view.restores).toHaveLength(2);
    expect(view.session().goneState).toBeNull();
  } finally {
    await view.cleanup();
  }
});

test("a restore refused by repository access opens the access recovery and keeps the Page", async () => {
  const view = await goneHarness();
  try {
    view.failRestore({
      kind: "repository_access_denied",
      reason: "not_checked",
      repositoryId: "repo-page",
      status: "unknown",
    });
    await act(async () => {
      await view.session().restoreGoneSource();
      await turn();
    });
    expect(view.session().recovery.open).toBe(true);
    expect(view.session().goneState).toEqual({ pending: false, error: null });
    expect(view.context().metadataDrafts.get("description")?.value).toBe(
      "Draft",
    );
  } finally {
    await view.cleanup();
  }
});

test("closing a gone Page without saving drops its work and closes it once, reading and writing nothing", async () => {
  let gone = 0;
  const toasts = captureToasts();
  const view = await goneHarness(() => (gone += 1));
  try {
    const reads = readCount(view);
    await act(async () => {
      await view.session().closeGoneSource();
    });
    expect(gone).toBe(1);
    expect(readCount(view)).toBe(reads);
    expect(view.restores).toHaveLength(0);
    expect(view.calls.includes("update_page_field")).toBe(false);
    expect(view.context().metadataDrafts.size).toBe(0);
    let ready = false;
    await act(async () => {
      ready = await view.session().prepareForNavigation();
    });
    expect(ready).toBe(true);
    expect(toasts.shown.map(({ message }) => message)).toEqual([
      m.page_gone_kept_title({ title: "App only" }),
    ]);
  } finally {
    toasts.restore();
    await view.cleanup();
  }
});

test("a gone Page file that comes back ends the gone state and saves the held draft against it", async () => {
  const view = await goneHarness();
  try {
    await pastFieldSaveDelay();
    expect(view.calls.includes("update_page_field")).toBe(false);
    view.pages.set(README, readmePage());
    await view.fileEvent(README, "file:created");
    expect(view.session().goneState).toBeNull();
    await pastFieldSaveDelay();
    expect(view.calls.includes("update_page_field")).toBe(true);
    expect(view.pages.get(README)?.meta.description).toBe("Draft");
    expect(view.context().metadataDrafts.size).toBe(0);
  } finally {
    await view.cleanup();
  }
});

for (const when of ["while it runs", "after it finished"] as const) {
  test(`an own deletion reported ${when} closes the Page without a message`, async () => {
    let gone = 0;
    const toasts = captureToasts();
    const view = await readyHarness({
      target: "page",
      onPageGone: () => (gone += 1),
    });
    try {
      view.onDeleteContent(async (path) => {
        view.pages.delete(README);
        if (when === "while it runs")
          await view.fileEvent(path, "file:deleted");
      });
      const { deletePage } = await import("../page-api");
      await act(async () => {
        await deletePage({ spacePath: view.spacePath, path: README });
        await turn();
      });
      if (when === "after it finished")
        await view.fileEvent(README, "file:deleted");
      expect(gone).toBe(1);
      expect(toasts.shown).toEqual([]);
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  });
}

test("an own deletion of the parent closes the Page silently and leaves a README owner missing", async () => {
  for (const target of ["page", "readme"] as const) {
    let gone = 0;
    const toasts = captureToasts();
    const view = await readyHarness({
      target,
      onPageGone: () => (gone += 1),
    });
    try {
      const { trackOwnContentDeletion } = await import("../page-api");
      await act(async () => {
        await trackOwnContentDeletion(
          { spacePath: view.spacePath, path: "app-only" },
          async () => {
            view.pages.delete(README);
          },
        );
      });
      await view.fileEvent(README, "file:deleted");
      expect(toasts.shown).toEqual([]);
      if (target === "page") expect(gone).toBe(1);
      else {
        expect(gone).toBe(0);
        expect(view.context().status).toBe("missing");
      }
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  }
});

test("the README of a home page inside a folder the sidebar moves saves its draft first and goes on at the new path; one an agent moves stays", async () => {
  const view = await harness({ target: "readme" });
  try {
    const from = "docs/kit/README.md";
    const to = "notes/kit/README.md";
    view.pages.set(from, { ...readmePage(), path: from });
    await view.render("docs/kit");
    await act(async () => {
      await turn();
      await turn();
    });
    expect(view.context().page?.path).toBe(from);
    // Typed before the move, its save still waits for the delay.
    await act(async () => {
      void view.context().updateField("description", "Typed");
      await turn();
    });
    expect(view.pages.get(from)?.meta.description).toBe("Before");

    const { trackOwnContentRelocation } = await import("../page-api");
    const { followContentRelocation } = await import("../navigation");
    // An agent's move reports no draft to save and leaves the home page.
    await act(async () => {
      followContentRelocation(view.spacePath, "root", "docs", "elsewhere");
      await turn();
    });
    expect(view.context().page?.path).toBe(from);

    let savedBeforeMove = "";
    await act(async () => {
      await trackOwnContentRelocation(
        { spacePath: view.spacePath, path: "docs" },
        async () => {
          savedBeforeMove = String(view.pages.get(from)?.meta.description);
          const moved = view.pages.get(from)!;
          view.pages.delete(from);
          view.pages.set(to, { ...moved, path: to });
        },
      );
      followContentRelocation(view.spacePath, "root", "docs", "notes", {
        homes: true,
      });
      await turn();
    });
    expect(savedBeforeMove).toBe("Typed");
    expect(view.context().page?.path).toBe(to);
    expect(view.context().pathHandoff).toEqual({
      previousPath: from,
      path: to,
    });
    // The owner resolves its new path; the README is not read again there.
    const reads = view.calls.filter((call) => call === "read_page").length;
    await view.render("notes/kit", "docs/kit");
    await act(async () => {
      await turn();
      await turn();
    });
    expect(view.calls.filter((call) => call === "read_page").length).toBe(
      reads,
    );
    expect(view.context().status).toBe("ready");
    expect(view.pages.has(from)).toBe(false);
    expect(view.pages.get(to)?.meta.description).toBe("Typed");
  } finally {
    await view.cleanup();
  }
});

test("a header read error names the failed read, keeps the backend text secondary and retries the read", async () => {
  const view = await harness({ target: "page", readError: true });
  try {
    const document = view.dom.window.document;
    const alert = document.querySelector('[role="alert"]')!;
    expect(alert.querySelector('[data-slot="alert-title"]')?.textContent).toBe(
      m.page_detail_read_error_title(),
    );
    expect(
      alert.querySelector('[data-slot="alert-description"] span')?.textContent,
    ).toBe("Error: Invalid frontmatter");
    const buttons = [...alert.querySelectorAll("button")];
    expect(buttons.map((button) => button.textContent)).toEqual([
      m.identity_load_retry(),
    ]);
    const reads = view.calls.filter((call) => call === "read_page").length;
    await act(async () => {
      buttons[0].click();
      await turn();
      await turn();
    });
    expect(view.calls.filter((call) => call === "read_page").length).toBe(
      reads + 1,
    );
  } finally {
    await view.cleanup();
  }
});

test("a directory owner whose README is gone shows the missing README state", async () => {
  let gone = 0;
  const view = await readyHarness({ onPageGone: () => (gone += 1) });
  try {
    view.pages.delete(README);
    await view.fileEvent(README, "file:deleted");
    expect(view.context().status).toBe("missing");
    expect(view.context().page).toBe(null);
    expect(gone).toBe(0);
  } finally {
    await view.cleanup();
  }
});

for (const loss of [
  "README",
  "owner folder first",
  "owner folder last",
] as const) {
  test(`a home page README with unsaved work keeps it open in the gone state when another writer takes away its ${loss}`, async () => {
    let gone = 0;
    const toasts = captureToasts();
    const view = await readyHarness({
      target: "readme",
      fieldError: `File not found: ${README}`,
      onPageGone: () => (gone += 1),
    });
    try {
      await typeHeldDraft(view);
      view.pages.delete(README);
      // The resolver may confirm the folder gone before or after the README
      // hears of its file.
      if (loss === "owner folder first") await view.goneOwner(true);
      await view.fileEvent(README, "file:deleted");
      if (loss === "owner folder last") await view.goneOwner(true);
      await act(async () => {
        await turn();
        await turn();
      });
      expect(gone).toBe(0);
      expect(view.context().status).toBe("ready");
      expect(view.session().goneState).toEqual({ pending: false, error: null });
      expect(
        view.dom.window.document
          .querySelector("[data-page-save-block]")
          ?.getAttribute("data-page-save-block"),
      ).toBe("gone");
      expect(toasts.shown).toEqual([
        {
          kind: "warning",
          message: m.page_gone_kept_title({ title: "App only" }),
          description: m.page_gone_kept_description(),
        },
      ]);
      // Nothing is written at the gone path, and the draft stays.
      await pastFieldSaveDelay();
      expect(view.calls.includes("update_page_field")).toBe(false);
      expect(view.context().metadataDrafts.get("description")?.value).toBe(
        "Draft",
      );
      // Closing without saving drops the work, reading and writing nothing:
      // a home page whose folder is gone closes, one that lost its README
      // shows the missing README.
      const reads = readCount(view);
      await act(async () => {
        await view.session().closeGoneSource();
        await turn();
      });
      expect(readCount(view)).toBe(reads);
      expect(view.restores).toHaveLength(0);
      expect(view.context().metadataDrafts.size).toBe(0);
      expect(view.session().goneState).toBeNull();
      if (loss === "README") {
        expect(gone).toBe(0);
        expect(view.context().status).toBe("missing");
      } else expect(gone).toBe(1);
      expect(toasts.shown).toHaveLength(1);
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  });
}

test("restoring a home page README whose owner folder is gone writes it with the draft at the same path", async () => {
  const view = await readyHarness({
    target: "readme",
    fieldError: `File not found: ${README}`,
  });
  try {
    await typeHeldDraft(view);
    view.pages.delete(README);
    await view.goneOwner(true);
    await view.fileEvent(README, "file:deleted");
    expect(view.session().goneState).not.toBeNull();
    await act(async () => {
      await view.session().restoreGoneSource();
      await turn();
    });
    expect(view.restores).toHaveLength(1);
    expect(view.restores[0]!.path).toBe(README);
    expect(
      (view.restores[0]!.page as { meta: { description: string } }).meta
        .description,
    ).toBe("Draft");
    expect(view.session().goneState).toBeNull();
    expect(view.context().status).toBe("ready");
    expect(view.context().metadataDrafts.size).toBe(0);
  } finally {
    await view.cleanup();
  }
});

test("a home page README in the gone state comes back with its folder and saves the held draft against it", async () => {
  let gone = 0;
  const view = await readyHarness({
    target: "readme",
    onPageGone: () => (gone += 1),
  });
  try {
    await typeHeldDraft(view);
    view.pages.delete(README);
    await view.goneOwner(true);
    await view.fileEvent(README, "file:deleted");
    expect(view.session().goneState).not.toBeNull();
    // The folder is moved back: the resolver finds it, and the README is read.
    view.pages.set(README, readmePage());
    await view.goneOwner(false);
    await view.fileEvent(README, "file:created");
    expect(view.session().goneState).toBeNull();
    await pastFieldSaveDelay();
    expect(view.pages.get(README)?.meta.description).toBe("Draft");
    expect(gone).toBe(0);
  } finally {
    await view.cleanup();
  }
});

test("a home page whose owner folder is gone closes at once without unsaved work and its README is not read for it", async () => {
  let gone = 0;
  const toasts = captureToasts();
  const view = await readyHarness({
    target: "readme",
    onPageGone: () => (gone += 1),
  });
  try {
    view.pages.delete(README);
    const reads = readCount(view);
    await view.goneOwner(true);
    expect(gone).toBe(1);
    expect(readCount(view)).toBe(reads);
    // The README hears of its file later and only shows it missing.
    await view.fileEvent(README, "file:deleted");
    expect(gone).toBe(1);
    expect(view.session().goneState).toBeNull();
    expect(toasts.shown).toEqual([]);
  } finally {
    toasts.restore();
    await view.cleanup();
  }
});

for (const order of ["README first", "owner first"] as const) {
  test(`an own deletion of a home page owner with unsaved work closes it as before, without the gone state (${order})`, async () => {
    let gone = 0;
    const toasts = captureToasts();
    const view = await readyHarness({
      target: "readme",
      fieldError: `File not found: ${README}`,
      onPageGone: () => (gone += 1),
    });
    try {
      await typeHeldDraft(view);
      const { trackOwnContentDeletion } = await import("../page-api");
      const deleted = deferred<void>();
      let deletion!: Promise<unknown>;
      await act(async () => {
        deletion = trackOwnContentDeletion(
          { spacePath: view.spacePath, path: "app-only" },
          async () => {
            view.pages.delete(README);
            await deleted.promise;
          },
        );
        await turn();
      });
      // The resolver may confirm the folder gone while the deletion runs.
      if (order === "owner first") await view.goneOwner(true);
      await act(async () => {
        deleted.resolve();
        await deletion;
        await turn();
        await turn();
      });
      if (order === "README first") await view.goneOwner(true);
      await act(async () => {
        await turn();
        await turn();
      });
      expect(view.session().goneState).toBeNull();
      expect(view.context().status).toBe("missing");
      expect(gone).toBe(1);
      expect(toasts.shown).toEqual([]);
    } finally {
      toasts.restore();
      await view.cleanup();
    }
  });
}

function installDomGlobals(dom: JSDOM) {
  Object.defineProperty(dom.window.HTMLElement.prototype, "scrollIntoView", {
    configurable: true,
    value: () => undefined,
  });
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
    localStorage: dom.window.localStorage,
    CustomEvent: dom.window.CustomEvent,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    DOMRect: dom.window.DOMRect,
    DocumentFragment: dom.window.DocumentFragment,
    KeyboardEvent: dom.window.KeyboardEvent,
    MouseEvent: dom.window.MouseEvent,
    PointerEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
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

test("a compact Page detail keeps a title name conflict inline without blocking the session", async () => {
  const view = await harness({
    presentation: "compact",
    fieldError: {
      kind: "page_name_conflict",
      conflict: {
        parentPath: "",
        conflicts: [{ path: "Taken/README.md", title: "Taken" }],
      },
    },
  });
  try {
    view.pages.set("peek/README.md", {
      path: "peek/README.md",
      body: "",
      meta: { title: "Peek", icon: null, created: "", updated: "", extra: {} },
    });
    await view.render("peek");
    expect(view.context().status).toBe("ready");
    view.failField(true);
    await act(async () => {
      await view.context().updateTitle("Taken");
      await turn();
    });
    const text = view.dom.window.document.body.textContent ?? "";
    expect(text.includes("A Page with this name already exists")).toBe(true);
    expect(text.includes("Taken/README.md")).toBe(true);
    expect(view.context().writeError).toBeNull();
    expect(view.context().metadataDrafts.size).toBe(0);
    expect(view.context().page?.meta.title).toBe("Peek");
    let ready = false;
    await act(async () => {
      ready = await view.session().prepareForNavigation();
    });
    expect(ready).toBe(true);
  } finally {
    await view.cleanup();
  }
});

for (const presentation of ["full", "compact"] as const) {
  test(`${presentation} header writes refused by access or failing keep their draft behind the indicator only`, async () => {
    const { toast } = await import("sonner");
    const showError = toast.error;
    const errors: unknown[] = [];
    toast.error = ((message: unknown) => {
      errors.push(message);
      return 0;
    }) as typeof toast.error;
    for (const fieldError of [
      {
        kind: "repository_access_denied",
        reason: "not_checked",
        repositoryId: "repo-page",
        status: "unknown",
      },
      new Error("Save failed"),
    ]) {
      const view = await readyHarness({ fieldError, presentation });
      try {
        const document = view.dom.window.document;
        expect(
          document.querySelector("time")?.textContent?.startsWith("upd."),
        ).toBe(true);
        view.failField(true);
        await act(async () => {
          const description = document.querySelector<HTMLTextAreaElement>(
            'textarea[aria-label="Add description"]',
          )!;
          description.focus();
          setInputValue(description, "Draft");
        });
        // A text field is saved after its typing pause.
        await act(async () => {
          await new Promise((resolve) =>
            setTimeout(resolve, PAGE_FIELD_TEXT_SAVE_DELAY_MS + 50),
          );
          for (let step = 0; step < 6; step += 1) await turn();
        });
        expect(view.calls.includes("update_page_field")).toBe(true);
        expect(view.context().metadataDrafts.get("description")?.value).toBe(
          "Draft",
        );
        // The indicator takes the place of the update time in the title row.
        expect(document.querySelector("time")).toBeNull();
        expect(document.querySelector("[data-page-save-block]") !== null).toBe(
          true,
        );
        expect(document.querySelector("[data-slot=alert]")).toBeNull();
        expect(errors).toEqual([]);
      } finally {
        await view.cleanup();
      }
    }
    toast.error = showError;
  });
}

test("a header write failure that keeps no draft is not one the indicator presents", async () => {
  const view = await readyHarness();
  try {
    expect(view.context().writeFailureShown(new Error("Disk full"))).toBe(
      false,
    );
    expect(
      view.context().writeFailureShown({ kind: "source_busy", path: README }),
    ).toBe(true);
    view.failField(true);
    await act(async () => {
      await view
        .context()
        .updateField("icon", "🚀")
        .catch(() => undefined);
    });
    expect(view.context().writeFailureShown(new Error("Save failed"))).toBe(
      true,
    );
  } finally {
    await view.cleanup();
  }
});

// The questions rendering this title run in the isolated Page session and
// Peek DOM tests, where Radix overlays mount reliably.
test("questions about unsaved changes name the Page by its unsaved title, Untitled when it is empty", async () => {
  let view = await readyHarness({}, readmePage({ title: " " }));
  try {
    expect(view.context().title).toBe(m.editor_untitled());
  } finally {
    await view.cleanup();
  }
  view = await readyHarness({ fieldError: new Error("Save failed") });
  try {
    expect(view.context().title).toBe("App only");
    view.failField(true);
    await act(async () => {
      await view
        .context()
        .updateTitle("Roadmap")
        .catch(() => undefined);
      await turn();
      await turn();
    });
    expect(view.context().metadataDrafts.get("title")?.value).toBe("Roadmap");
    expect(view.context().title).toBe("Roadmap");
    expect(view.context().page?.meta.title).toBe("App only");
  } finally {
    await view.cleanup();
  }
});

function setInputValue(input: HTMLTextAreaElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(
    input.ownerDocument.defaultView!.HTMLTextAreaElement.prototype,
    "value",
  )?.set;
  setter?.call(input, value);
  input.dispatchEvent(
    new input.ownerDocument.defaultView!.Event("input", { bubbles: true }),
  );
  // React detects the change through the legacy event in this DOM.
  const propertyChange = new input.ownerDocument.defaultView!.Event(
    "propertychange",
    { bubbles: true },
  );
  Object.defineProperty(propertyChange, "propertyName", { value: "value" });
  input.dispatchEvent(propertyChange);
}

test("cover leaf handoff flushes writes, saves canonical metadata, and retries metadata only", async () => {
  const view = await harness({ target: "page" });
  try {
    const leaf = "Plan.md";
    const canonical = "Plan/README.md";
    const oldCover = {
      type: "image",
      path: ".assets/old.png",
      position: 72,
    } as const;
    const newCover = {
      type: "image",
      path: "Plan/cover.png",
      position: 50,
    } as const;
    view.pages.set(leaf, {
      path: leaf,
      body: "Retained body",
      meta: {
        title: "Plan",
        icon: null,
        cover: oldCover,
        created: "",
        updated: "",
        extra: {},
      },
    });
    await view.render("Plan", "Plan", leaf);
    expect(view.context().status).toBe("ready");
    let bodyFlushed = false;
    const removeBody = view.session().registerPersistence("body", {
      flush: async () => {
        bodyFlushed = true;
      },
      discard: async () => {},
    });
    await act(async () => {
      void view.context().updateField("description", "Pending metadata");
      await turn();
    });
    view.selectCover("/device/cover.png");
    view.onCoverImport(async (input) => {
      expect(input).toMatchObject({
        projectPath: view.spacePath,
        spaceId: null,
        contentPath: leaf,
        sourcePath: "/device/cover.png",
      });
      expect(bodyFlushed).toBe(true);
      expect(view.pages.get(leaf)?.meta.description).toBe("Pending metadata");
      const page = view.pages.get(leaf)!;
      view.pages.delete(leaf);
      view.pages.set(canonical, { ...page, path: canonical });
      expect(view.pages.get(canonical)?.meta.cover).toEqual(oldCover);
      expect(view.context().page?.meta.cover).toEqual(oldCover);

      view.failField(true); // Only the separately subsequent cover metadata fails.
      return {
        contentPath: canonical,
        attachmentPath: "Plan/cover.png",
        markdownUrl: "cover.png",
        coverPath: "Plan/cover.png",
        fileName: "cover.png",
        mime: "image/png",
        sizeBytes: 20,
        changedPaths: [canonical, "Plan/cover.png"],
      };
    });
    await act(async () => {
      await view.context().uploadCover();
      await turn();
    });
    expect(view.context().page?.path).toBe(canonical);
    expect(view.context().pathHandoff).toEqual({
      previousPath: leaf,
      path: canonical,
    });
    expect(view.pages.get(canonical)?.meta.cover).toEqual(oldCover);
    expect(view.context().page?.meta.cover).toEqual(oldCover);
    expect(view.context().metadataDrafts.get("cover")?.value).toEqual(newCover);
    expect(view.context().writeError).not.toBeNull();
    expect(
      view.fieldInputs
        .filter((input) => input.field === "cover")
        .map((input) => input.filePath),
    ).toEqual([canonical]);
    // The app shell accepts the canonical handoff by changing props on the
    // existing opening. Failed metadata is still owned by that same session.
    await view.render("Plan", "Plan", canonical);
    expect(view.context().metadataDrafts.get("cover")?.value).toEqual(newCover);
    view.failField(false);
    await act(async () => {
      await view.context().retryWrites();
      await turn();
    });
    expect(view.pages.get(canonical)?.meta.cover).toEqual(newCover);
    expect(view.context().page?.meta.cover).toEqual(newCover);
    const source = view.sourceInputs.at(-1);
    expect(source).toMatchObject({
      projectPath: view.spacePath,
      spaceId: null,
      targetPath: newCover.path,
      kind: "asset",
    });
    expect(source).not.toHaveProperty("documentPath");
    expect(
      view.dom.window.document
        .querySelector('img[src^="svode-content://"]')
        ?.getAttribute("src"),
    ).toBe(
      `svode-content://localhost/cover-source-${view.sourceInputs.length}`,
    );
    expect(view.context().metadataDrafts.size).toBe(0);
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(1);
    expect(
      view.fieldInputs
        .filter((input) => input.field === "cover")
        .map((input) => input.filePath),
    ).toEqual([canonical, canonical]);
    removeBody();
  } finally {
    await view.cleanup();
  }
});

test("cover cancellation and definite import refusal do not change existing metadata", async () => {
  const view = await harness({ target: "page" });
  try {
    const path = "Plan/README.md";
    const oldCover = { type: "color", value: "green" } as const;
    view.pages.set(path, {
      path,
      body: "Body",
      meta: {
        title: "Plan",
        icon: null,
        cover: oldCover,
        created: "",
        updated: "",
        extra: {},
      },
    });
    await view.render("Plan");
    view.selectCover(null);
    await act(async () => {
      await view.context().uploadCover();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(0);
    view.selectCover("/device/cover.png");
    view.onCoverImport(async () => {
      throw {
        class: "operation",
        evidence: { kind: "attachment_import_cancelled" },
      };
    });
    await act(async () => {
      await view.context().uploadCover();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(1);
    expect(
      view.fieldInputs.filter((input) => input.field === "cover"),
    ).toHaveLength(0);
    expect(view.context().page?.meta.cover).toEqual(oldCover);
    view.onCoverImport(async () => {
      throw {
        class: "operation",
        evidence: { kind: "lfs_not_ready", reason: "lfs_tooling_unavailable" },
      };
    });
    await act(async () => {
      await view.context().uploadCover();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(2);
    expect(
      view.fieldInputs.filter((input) => input.field === "cover"),
    ).toHaveLength(0);
    expect(view.context().page?.meta.cover).toEqual(oldCover);
    expect(view.context().coverUploadBusy).toBe(false);
  } finally {
    await view.cleanup();
  }
});

test("a lost cover publication response checks the key before updating metadata", async () => {
  const view = await harness({ target: "page" });
  try {
    const path = "Plan/README.md";
    const key = { instanceId: "fixture-instance", key: "fixture-operation" };
    view.pages.set(path, {
      path,
      body: "Body",
      meta: {
        title: "Plan",
        icon: null,
        cover: { type: "color", value: "green" },
        created: "",
        updated: "",
        extra: {},
      },
    });
    await view.render("Plan");
    view.selectCover("/device/cover.png");
    view.onCoverImport(async () => {
      throw { class: "creation_outcome_unknown", key };
    });
    view.onCoverCheck(async (input) => {
      expect(input).toMatchObject({ projectPath: view.spacePath, key });
      return {
        contentPath: path,
        attachmentPath: "Plan/cover.png",
        markdownUrl: "cover.png",
        coverPath: "Plan/cover.png",
        fileName: "cover.png",
        mime: "image/png",
        sizeBytes: 20,
        changedPaths: ["Plan/cover.png"],
      };
    });
    await act(async () => {
      await view.context().uploadCover();
      await turn();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(1);
    expect(
      view.calls.filter((c) => c === "check_attachment_import"),
    ).toHaveLength(1);
    expect(
      view.fieldInputs.filter((input) => input.field === "cover"),
    ).toHaveLength(1);
    expect(view.pages.get(path)?.meta.cover).toEqual({
      type: "image",
      path: "Plan/cover.png",
      position: 50,
    });
  } finally {
    await view.cleanup();
  }
});

test("an unresolved cover import gates the canonical owner through handoff and a reopened surface", async () => {
  const view = await harness({ target: "page" });
  const originalWarning = toast.warning;
  let checkAgain: (() => void) | undefined;
  toast.warning = ((
    message: unknown,
    data?: {
      action?: {
        label: string;
        onClick: (event: { preventDefault(): void }) => void;
      };
    },
  ) => {
    if (String(message) === m.runtime_error_outcome_unknown() && data?.action)
      checkAgain = () => data.action!.onClick({ preventDefault() {} });
    return 1;
  }) as typeof toast.warning;
  try {
    const leaf = "Plan.md",
      canonical = "Plan/README.md";
    const result = {
      contentPath: canonical,
      attachmentPath: "Plan/cover.png",
      markdownUrl: "cover.png",
      coverPath: "Plan/cover.png",
      fileName: "cover.png",
      mime: "image/png",
      sizeBytes: 20,
      changedPaths: [canonical, "Plan/cover.png"],
    };
    const original: Page = {
      path: leaf,
      body: "Body",
      meta: {
        title: "Plan",
        icon: null,
        cover: { type: "color", value: "green" },
        created: "",
        updated: "",
        extra: {},
      },
    };
    view.pages.set(leaf, original);
    await view.render("Plan", "Plan", leaf);
    view.selectCover("/device/cover.png");
    view.onCoverImport(async () => {
      view.pages.delete(leaf);
      view.pages.set(canonical, { ...original, path: canonical });
      throw {
        class: "creation_outcome_unknown",
        key: { instanceId: "test", key: "accepted" },
      };
    });
    let serverReady = false;
    view.onCoverCheck(async () => {
      if (!serverReady) throw { class: "runtime_unavailable" };
      return result;
    });
    await act(async () => {
      await view.context().uploadCover();
      await turn();
    });
    expect(checkAgain).toBeDefined();
    expect(view.context().coverUploadBusy).toBe(true);
    // The runtime's relocation report can precede the keyed response.
    await act(async () => {
      view.context().adoptPath(canonical);
      await turn();
    });
    await view.render("Plan", "Plan", canonical);
    expect(view.context().page?.path).toBe(canonical);
    expect(view.context().coverUploadBusy).toBe(true);
    await act(async () => {
      await view.context().uploadCover();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(1);
    // A reopened renderer has the same logical owner but no old hook state.
    await view.render("Plan", "reopened", canonical, "reopened");
    expect(view.context().coverUploadBusy).toBe(true);
    await act(async () => {
      await view.context().uploadCover();
    });
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(1);
    serverReady = true;
    await act(async () => {
      checkAgain!();
      await turn();
      await turn();
    });
    // The old renderer no longer applies active state. The fake shell has
    // no admitted original project, so it keeps a metadata-only retry.
    expect(view.context().coverUploadBusy).toBe(false);
    expect(
      view.fieldInputs.filter((input) => input.field === "cover"),
    ).toHaveLength(0);
    expect(view.pages.get(canonical)?.meta.cover).toEqual(original.meta.cover);
  } finally {
    toast.warning = originalWarning;
    await view.cleanup();
  }
});

test("a title rename completed during cover preflight never opens a picker for the retired owner path", async () => {
  const view = await harness({ target: "page", renameOnTitle: true });
  try {
    const path = "Plan/README.md";
    view.pages.set(path, {
      path,
      body: "Body",
      meta: { title: "Plan", icon: null, created: "", updated: "", extra: {} },
    });
    await view.render("Plan");
    view.selectCover("/device/cover.png");
    const release = deferred<void>();
    view.delayFields(release.promise);
    let title!: Promise<void>, upload!: Promise<void>;
    await act(async () => {
      title = view.context().updateTitle("Renamed");
      await turn();
      upload = view.context().uploadCover();
      await turn();
    });
    expect(view.calls.filter((c) => c === "plugin:dialog|open")).toHaveLength(
      0,
    );
    await act(async () => {
      release.resolve();
      await title;
      await upload;
      await turn();
    });
    expect(view.context().page?.path).toBe("Renamed/README.md");
    expect(view.calls.filter((c) => c === "plugin:dialog|open")).toHaveLength(
      0,
    );
    expect(
      view.calls.filter((c) => c === "managed_attachment_import"),
    ).toHaveLength(0);
    expect(view.context().coverUploadBusy).toBe(false);
  } finally {
    await view.cleanup();
  }
});

test("native Quit seals the actual metadata owner without blocking a previously accepted field save", async () => {
  const { beginContentQuitHold } = await import("@/features/artifact");
  const view = await readyHarness();
  const delayed = deferred<void>();
  let hold: ReturnType<typeof beginContentQuitHold> = null;
  try {
    view.delayFields(delayed.promise);
    let accepted!: Promise<void>;
    await act(async () => {
      accepted = view
        .context()
        .updateField("description", "before Quit", { flush: true });
      await turn();
    });
    hold = beginContentQuitHold(() => {});
    expect(hold).not.toBeNull();
    await expect(
      view.context().updateField("description", "late edit", { flush: true }),
    ).rejects.toThrow(/Quit/);
    let ready = false;
    await act(async () => {
      delayed.resolve();
      await accepted;
      ready = await view.session().prepareForNavigation();
    });
    expect(ready).toBe(true);
    expect(
      view.fieldInputs.some((input) => input.value === "before Quit"),
    ).toBe(true);
    expect(view.fieldInputs.some((input) => input.value === "late edit")).toBe(
      false,
    );
    expect(await hold!.prepare()).toBe("ready");
    hold!.release();
    await act(async () => {
      await view
        .context()
        .updateField("description", "after cancel", { flush: true });
    });
    expect(
      view.fieldInputs.some((input) => input.value === "after cancel"),
    ).toBe(true);
  } finally {
    hold?.release();
    await view.cleanup();
  }
});

// The dialog portal chooses its DOM-dependent implementation on first import.
// As in the Page session DOM suite, run this portal assertion in a fresh Bun
// process so unrelated earlier tests cannot cache the non-DOM implementation.
const nativeCancellationTitle =
  "native cancellation dismisses only the existing failed-save question while retaining its draft";
if (process.env.SVODE_PAGE_DETAIL_QUIT_DOM !== "1") {
  test(
    nativeCancellationTitle,
    () => {
      const result = spawnSync(
        process.execPath,
        [
          "test",
          "--test-name-pattern",
          nativeCancellationTitle,
          fileURLToPath(import.meta.url),
        ],
        {
          env: { ...process.env, SVODE_PAGE_DETAIL_QUIT_DOM: "1" },
          encoding: "utf8",
        },
      );
      if (result.status !== 0) throw new Error(result.stdout + result.stderr);
      expect(result.status).toBe(0);
    },
    15_000,
  );
} else
  test(nativeCancellationTitle, async () => {
    const {
      beginContentQuitHold,
      registerSupplementalContentDeactivation,
      isActiveContentAwaitingDecision,
    } = await import("@/features/artifact");
    const view = await readyHarness();
    const removeGuard = registerSupplementalContentDeactivation(async () =>
      (await view.session().prepareToLeave())
        ? ("ready" as const)
        : ("blocked" as const),
    );
    let hold: ReturnType<typeof beginContentQuitHold> = null;
    try {
      view.failField(true);
      await act(async () => {
        await view
          .context()
          .updateField("description", "failed draft", { flush: true })
          .catch(() => undefined);
      });
      hold = beginContentQuitHold(() => {});
      let ready!: Promise<"ready" | "blocked">;
      await act(async () => {
        ready = hold!.prepare();
        // Flush the actual save/decision transition, not a fixed number of
        // event-loop turns; persistence can take longer in the full suite.
        const decision = async () => {
          const deadline = Date.now() + 1000;
          while (!isActiveContentAwaitingDecision()) {
            if (Date.now() >= deadline)
              throw new Error("Save question did not open");
            await turn();
          }
        };
        await Promise.race([
          decision(),
          ready.then((result) => {
            throw new Error(
              `Quit resolved before the save question: ${result}`,
            );
          }),
        ]);
      });
      expect(
        view.dom.window.document.querySelector(
          "[data-page-discard-confirmation]",
        ),
      ).not.toBeNull();
      await act(async () => {
        hold!.release();
        expect(await ready).toBe("blocked");
      });
      expect(view.context().metadataDrafts.get("description")?.value).toBe(
        "failed draft",
      );
    } finally {
      hold?.release();
      removeGuard();
      await view.cleanup();
    }
  });
