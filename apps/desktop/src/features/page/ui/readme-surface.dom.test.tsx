import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import * as m from "@/paraglide/messages.js";
import { getLocale, setLocale } from "@/paraglide/runtime.js";

// The editor mock must not reach other test files of the same process.
const isolated = process.env.SVODE_README_SURFACE_DOM === "1";
if (!isolated) {
  test("README surface DOM scenarios", () => {
    const result = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_README_SURFACE_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (result.status !== 0) throw new Error(result.stdout + result.stderr);
    expect(result.status).toBe(0);
  }, 30000);
}
const domTest = (isolated ? test : () => undefined) as typeof test;

let editorProps: {
  saveFailureShown?: () => boolean;
  initialPage?: { body: string };
} = {};
if (isolated) {
  mock.module("@/features/editor", () => ({
    PlateDocumentEditor: (props: typeof editorProps) => {
      editorProps = props;
      return <div data-editor>{props.initialPage?.body}</div>;
    },
  }));
}

domTest(
  "an explicit save failure stays silent while the save block indicator shows",
  async () => {
    const dom = new JSDOM(
      "<!doctype html><html><body><div id=app></div></body></html>",
      { pretendToBeVisual: true, url: "http://localhost/" },
    );
    const restore = installDomGlobals(dom);
    const spacePath = `/readme-surface-${Math.random()}`;
    mockNativeIpc(
      async (command) => {
        if (command === "repository_access_get")
          return {
            checkedAt: null,
            expiresAt: null,
            generation: 1,
            lastKnownStatus: null,
            reason: null,
            repositoryId: spacePath,
            status: "local",
          };
        if (command === "read_page")
          return {
            path: "page.md",
            body: "",
            meta: {
              title: "Page",
              icon: null,
              created: "",
              updated: "",
              extra: {},
            },
          };
        return null;
      },
      { shouldMockEvents: true },
    );
    const { PageDetailProvider } = await import("../hooks/page-detail-context");
    const { PageSurfaceSessionProvider, usePageSurfaceSession } =
      await import("../hooks/page-surface-context");
    const { ReadmeSurface } = await import("./readme-surface");
    let session!: ReturnType<typeof usePageSurfaceSession>;
    function Probe() {
      const current = usePageSurfaceSession();
      useEffect(() => {
        session = current;
      });
      return <ReadmeSurface />;
    }
    const root = createRoot(dom.window.document.getElementById("app")!);
    try {
      await act(async () => {
        root.render(
          <PageSurfaceSessionProvider
            displayName="Page"
            displayPath="page.md"
            spacePath={spacePath}
            targetKey={spacePath}
          >
            <PageDetailProvider
              spacePath={spacePath}
              spaceId="root"
              readmePath="page.md"
              ownerPath="."
              target="page"
              onOpenPath={() => undefined}
            >
              <Probe />
            </PageDetailProvider>
          </PageSurfaceSessionProvider>,
        );
        for (let step = 0; step < 5; step += 1) await nextTurn();
      });
      expect(editorProps.saveFailureShown?.()).toBe(false);

      const conflict = {
        status: "ready" as const,
        pending: null,
        failure: null,
        writeDraft: () => undefined,
        loadFile: () => undefined,
        retryRead: () => undefined,
      };
      await act(async () => session.reportSourceConflict(conflict));
      expect(editorProps.saveFailureShown?.()).toBe(true);

      await act(async () => session.reportSourceConflict(null));
      expect(editorProps.saveFailureShown?.()).toBe(false);
    } finally {
      await act(async () => root.unmount());
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  },
);

for (const locale of ["en", "ru"] as const) {
  domTest(
    "README errors, retry and a late reply from another project in " + locale,
    async () => {
      const original = getLocale();
      const dom = new JSDOM("<div id=app></div>", { url: "http://localhost/" });
      const restore = installDomGlobals(dom);
      await setLocale(locale, { reload: false });
      const doc = dom.window.document;
      const root = createRoot(doc.getElementById("app")!);
      const reads: unknown[] = [];
      const opened: string[] = [];
      let creates = 0;
      const page = (body: string) => ({
        path: "README.md",
        body,
        meta: {
          title: "Page",
          icon: null,
          created: "",
          updated: "",
          extra: {},
        },
      });
      const stale = Promise.withResolvers<ReturnType<typeof page>>();
      let read = () =>
        Promise.reject<unknown>({
          class: "operation",
          code: "unknown",
          evidence: { message: "private details", path: "README.md" },
        });
      mockNativeIpc(
        (command, args) => {
          if (command === "read_page") {
            reads.push(args);
            return read();
          }
          if (command === "create_page") creates++;
          if (command === "repository_access_get")
            return {
              generation: 1,
              repositoryId: (args as { space: string }).space,
              status: "local",
            };
          return null;
        },
        { shouldMockEvents: true },
      );
      const { PageDetailProvider } =
        await import("../hooks/page-detail-context");
      const { PageSurfaceSessionProvider } =
        await import("../hooks/page-surface-context");
      const { ReadmeSurface } = await import("./readme-surface");
      const render = (space: string) =>
        act(async () => {
          root.render(
            <PageSurfaceSessionProvider
              displayName="Home"
              displayPath="README.md"
              spacePath={space}
              targetKey={space}
            >
              <PageDetailProvider
                projectPath={space}
                spacePath={space}
                spaceId="root"
                readmePath="README.md"
                ownerPath="."
                onOpenPath={(path) => opened.push(path)}
              >
                <ReadmeSurface />
              </PageDetailProvider>
            </PageSurfaceSessionProvider>,
          );
        });
      const buttons = () => [...doc.querySelectorAll("button")];
      const detail = () =>
        doc.querySelector('[data-slot="alert-description"] span')?.textContent;
      const retry = (next: typeof read) =>
        act(async () => {
          read = next;
          buttons()[0].click();
        });
      try {
        await render("/first");
        expect(
          doc.querySelector('[data-slot="alert-title"]')?.textContent,
        ).toBe(m.scope_readme_error_title());
        expect(detail()).toBe(m.page_detail_read_retry());
        expect(buttons().map((button) => button.textContent)).toEqual([
          m.identity_load_retry(),
          m.scope_readme_open_file(),
        ]);
        buttons()[1].click();
        expect(opened).toEqual(["README.md"]);
        await retry(async () => {
          throw "Invalid frontmatter";
        });
        expect(detail()).toBe("Invalid frontmatter");
        await retry(async () => {
          throw { class: "transport_busy" };
        });
        expect(detail()).toBe(m.page_detail_read_busy());
        await retry(async () => {
          throw {
            class: "operation",
            code: "repository_access_denied",
            evidence: {
              kind: "repository_access_denied",
              message: "private details",
            },
          };
        });
        expect(detail()).toBe(m.page_detail_read_denied());
        await retry(async () => {
          throw { class: "address_denied", message: "private details" };
        });
        expect(detail()).toBe(m.page_detail_read_denied());
        await retry(async () => {
          throw { class: "runtime_unavailable" };
        });
        expect(detail()).toBe(m.runtime_error_connection_unavailable());
        await retry(async () => page(""));
        expect(doc.querySelector("[data-editor]")?.textContent).toBe("");
        expect(doc.querySelector("[role=alert]")).toBeNull();
        expect(reads).toEqual(
          Array(7).fill({ space: "/first", path: "README.md" }),
        );

        read = () => stale.promise;
        await render("/second");
        expect(reads.at(-1)).toEqual({ space: "/second", path: "README.md" });
        read = async () => page("Current description");
        await render("/third");
        await act(async () => stale.resolve(page("Old description")));
        expect(doc.querySelector("[data-editor]")?.textContent).toBe(
          "Current description",
        );
        read = async () => {
          throw "File not found: /fourth/README.md";
        };
        await render("/fourth");
        expect(doc.body.textContent).toContain(m.scope_readme_missing_title());
        expect(
          buttons().some(
            (button) => button.textContent === m.scope_readme_create(),
          ),
        ).toBe(true);
        expect(creates).toBe(0);
      } finally {
        await act(async () => root.unmount());
        clearNativeMocks();
        await setLocale(original, { reload: false });
        restore();
        dom.window.close();
      }
    },
  );
}

function nextTurn() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    CustomEvent: dom.window.CustomEvent,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    document: dom.window.document,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    navigator: dom.window.navigator,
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
