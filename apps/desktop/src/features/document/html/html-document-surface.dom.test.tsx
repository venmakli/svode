import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { JSDOM } from "jsdom";

if (process.env.SVODE_HTML_DOCUMENT_DOM !== "1") {
  test("HTML document surface DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_HTML_DOCUMENT_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30000);
} else {
  const dom = new JSDOM(
    "<!doctype html><html class=light><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost" },
  );
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    localStorage: dom.window.localStorage,
    HTMLElement: dom.window.HTMLElement,
    HTMLIFrameElement: dom.window.HTMLIFrameElement,
    Element: dom.window.Element,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    Event: dom.window.Event,
    CustomEvent: dom.window.CustomEvent,
    MutationObserver: dom.window.MutationObserver,
    getComputedStyle: dom.window.getComputedStyle,
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    IS_REACT_ACT_ENVIRONMENT: true,
    ResizeObserver: class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  })) {
    Object.defineProperty(globalThis, key, {
      configurable: true,
      writable: true,
      value,
    });
  }
  dom.window.matchMedia = (() => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  })) as unknown as typeof window.matchMedia;

  mock.module("@pierre/diffs/react", () => ({
    File: ({ file }: { file: { name: string; contents: string } }) => (
      <pre data-source-file={file.name}>{file.contents}</pre>
    ),
  }));

  const doc = dom.window.document;
  const SOURCE = "<!doctype html><title>Report</title>";

  interface Fixture {
    serveFailure: object | null;
    inspectFailure: object | null;
    sizeBytes: number;
    generation: string;
    /** Holds `open_web_viewport` until it resolves. */
    serveGate: Promise<void> | null;
    inspectGate: Promise<void> | null;
    sourceToken: string;
    invalidBeforeSubscribe: boolean;
    saveGate?: Promise<"saved" | "cancelled">;
    /** The file as it is on disk, and the encoding Rust names for it. */
    sourceBytes: Uint8Array;
    encoding: string | undefined;
  }
  let fixture: Fixture;
  let calls: Array<{ command: string; args: Record<string, unknown> }>;
  let served = 0;

  function reset(overrides: Partial<Fixture> = {}) {
    fixture = {
      serveFailure: null,
      inspectFailure: null,
      sizeBytes: SOURCE.length,
      generation: "g1",
      serveGate: null,
      inspectGate: null,
      sourceToken: "source-token",
      invalidBeforeSubscribe: false,
      sourceBytes: new TextEncoder().encode(SOURCE),
      encoding: "utf-8",
      ...overrides,
    };
    calls = [];
  }
  reset();

  const settle = () => new Promise((resolve) => setTimeout(resolve, 30));

  async function setup() {
    globalThis.fetch = (async () => {
      calls.push({ command: "content-source-fetch", args: {} });
      return new Response(fixture.sourceBytes.slice().buffer);
    }) as unknown as typeof fetch;
    const { mockNativeIpc } = await import("@/platform/native/testing");
    mockNativeIpc(
      async (command, args) => {
        calls.push({ command, args: (args ?? {}) as Record<string, unknown> });
        switch (command) {
          case "open_web_viewport":
            if (fixture.serveGate) await fixture.serveGate;
            if (fixture.serveFailure) throw fixture.serveFailure;
            served += 1;
            return {
              capabilityToken: `token-${served}`,
              viewportUrl: `http://127.0.0.1:${4000 + served}/report.html`,
              sizeBytes: fixture.sizeBytes,
              modifiedAt: "2026-11-02T10:00:00Z",
            };
          case "inspect_session_web_viewport":
          case "content_source_issue": {
            const snapshot = { ...fixture };
            if (snapshot.inspectGate) await snapshot.inspectGate;
            if (snapshot.inspectFailure) throw snapshot.inspectFailure;
            return {
              format: "html",
              sizeBytes: snapshot.sizeBytes,
              generation: snapshot.generation,
              capabilityToken: snapshot.sourceToken,
              modifiedAt: "2026-11-02T10:00:00Z",
              encoding: snapshot.encoding,
            };
          }
          case "content_source_revoke":
          case "cancel_content_copy":
            return null;
          case "save_content_copy":
            return fixture.saveGate ?? "saved";
          case "document_list_external_apps":
            return [];
          case "validate_web_viewport":
            if (fixture.invalidBeforeSubscribe) {
              fixture.invalidBeforeSubscribe = false;
              throw { class: "address_denied" };
            }
            return null;
          case "set_web_viewport_theme":
          case "revoke_web_viewport":
          case "list_project_openers":
            return command === "list_project_openers" ? [] : null;
          default:
            throw new Error(`Unexpected command: ${command}`);
        }
      },
      { shouldMockEvents: true },
    );
    (
      window as unknown as {
        __TAURI_INTERNALS__: {
          convertFileSrc: (path: string, protocol: string) => string;
        };
      }
    ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
      `${protocol}://localhost/${path}`;
    const { emit } = await import("@/platform/native/events");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { ThemeProvider } = await import("@/components/ui/theme-provider");
    const { DocumentSurface } = await import("@/features/document/app-shell");
    return { emit, TooltipProvider, ThemeProvider, DocumentSurface };
  }

  async function render(
    props: {
      onClose?: () => void;
      onOpenFullPage?: () => void;
      /** The main area: the top bar elements go to its header. */
      main?: boolean;
      strict?: boolean;
      project?: string;
      session?: boolean;
      twoSession?: boolean;
    } = {},
  ) {
    const { emit, TooltipProvider, ThemeProvider, DocumentSurface } =
      await setup();
    const container = doc.getElementById("app")!;
    let root: Root;
    const sessionFile = props.session
      ? {
          path: "report.html",
          sessionSourceKey: "personal-html",
          sessionHtmlSource: {
            openingEpoch: (
              await import("@/features/space")
            ).getRootOpeningEpoch(),
            intent: {
              projectPath: 'svode-remote:["host","copy"]',
              session: {
                agent: "fixture",
                namespace: "acp" as const,
                sessionId: "exact",
              },
              reference: {
                kind: "activity" as const,
                item: {
                  itemId: "item",
                  selector: {
                    kind: "text" as const,
                    literal: "../outside/report.html",
                    syntax: "link" as const,
                  },
                },
              },
              expectedParticipant: "participant",
              lease: "source-lease",
            },
          },
          inspect: async () => {
            throw new Error("not independent raw");
          },
          read: async () => {
            throw new Error("not local read");
          },
          externalOpen: {
            preferenceKey: "html",
            listApps: async () => [],
            open: async () => {
              throw new Error("not external open");
            },
          },
        }
      : null;
    const surface = sessionFile ? (
      <>
        <DocumentSurface file={sessionFile} onClose={() => {}} />
        {props.twoSession && (
          <DocumentSurface
            file={{ ...sessionFile, sessionSourceKey: "personal-html-second" }}
            onClose={() => {}}
          />
        )}
      </>
    ) : props.main ? (
      <DocumentSurface
        path="reports/report.html"
        projectPath={props.project ?? "/project"}
        spaceId={null}
        spacePath={props.project ?? "/project"}
        renderMainHeader={({ objectActions, viewTools }) => (
          <header data-main-header>
            <nav>reports / report.html</nav>
            {objectActions}
            {viewTools}
          </header>
        )}
      />
    ) : (
      <DocumentSurface
        path="reports/report.html"
        projectPath={props.project ?? "/project"}
        spaceId={null}
        spacePath={props.project ?? "/project"}
        onClose={props.onClose ?? (() => {})}
        onOpenFullPage={props.onOpenFullPage}
      />
    );
    const tree = (
      <ThemeProvider theme="light" setTheme={() => {}}>
        <TooltipProvider>{surface}</TooltipProvider>
      </ThemeProvider>
    );
    await act(async () => {
      root = createRoot(container);
      root.render(props.strict ? <StrictMode>{tree}</StrictMode> : tree);
    });
    await act(settle);
    return {
      emit,
      unmount: async () => {
        await act(async () => root.unmount());
        await act(settle);
      },
    };
  }

  const frame = () => doc.querySelector<HTMLIFrameElement>("iframe");
  const skeleton = () => doc.querySelector('[data-html-document="loading"]');
  const button = (name: string) =>
    [...doc.querySelectorAll<HTMLButtonElement>("button")].find(
      (candidate) =>
        candidate.getAttribute("aria-label") === name ||
        candidate.textContent?.trim() === name,
    );
  const commands = (name: string) =>
    calls.filter((call) => call.command === name);

  async function loadFrame() {
    await act(async () => {
      frame()!.dispatchEvent(new dom.window.Event("load"));
    });
  }

  test("opens the live page by default and reloads it without a skeleton", async () => {
    reset();
    const view = await render();
    const page = frame()!;
    expect(page.getAttribute("src")).toBe(
      `http://127.0.0.1:${4000 + served}/report.html`,
    );
    expect(page.getAttribute("sandbox")).toBe(
      "allow-downloads allow-forms allow-modals allow-popups allow-same-origin allow-scripts",
    );
    expect(page.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(commands("open_web_viewport")[0].args).toEqual({
      source: {
        kind: "project",
        profile: "html",
        projectPath: "/project",
        spaceId: null,
        targetPath: "reports/report.html",
      },
      theme: "light",
    });
    expect(skeleton() === null).toBe(false);
    await loadFrame();
    expect(skeleton()).toBeNull();
    expect(button("Preview")?.getAttribute("data-state")).toBe("on");

    // A file of the root changed: the page loads again, without a skeleton.
    const token = commands("open_web_viewport").length;
    fixture.generation = "g2";
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: `token-${served}`,
      });
    });
    await act(settle);
    expect(frame() !== page).toBe(true);
    expect(skeleton()).toBeNull();
    expect(commands("open_web_viewport").length).toBe(token);

    // Another serving's change is not this page's.
    const current = frame();
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: "token-other",
      });
    });
    await act(settle);
    expect(frame()).toBe(current);

    // Reload.
    const priorToken = "token-" + served;
    await act(async () => button("Reload")!.click());
    await act(settle);
    expect(frame() !== current).toBe(true);
    expect(commands("open_web_viewport").length).toBe(token + 1);
    expect(
      commands("revoke_web_viewport").some(
        (call) => call.args.capabilityToken === priorToken,
      ),
    ).toBe(true);
    await view.unmount();
  });

  test("session HTML uses the isolated exact source, paired raw save and terminal retirement", async () => {
    reset();
    const view = await render({ session: true });
    const token = `token-${served}`;
    expect(frame()).not.toBeNull();
    expect(commands("open_web_viewport")[0]?.args.source).toMatchObject({
      kind: "session",
      projectPath: 'svode-remote:["host","copy"]',
      lease: "source-lease",
      expectedParticipant: "participant",
      session: { sessionId: "exact" },
      reference: { item: { itemId: "item" } },
    });
    expect(commands("inspect_session_web_viewport")[0]?.args).toEqual({
      capabilityToken: token,
    });
    expect(commands("content_source_issue")).toHaveLength(0);
    await loadFrame();
    await act(async () => button("Source")!.click());
    await act(settle);
    expect(doc.querySelector("[data-source-file]")?.textContent).toBe(SOURCE);
    await act(async () => {
      button("Save a copy")!.click();
      await settle();
    });
    expect(commands("save_content_copy")[0]?.args).toMatchObject({
      capabilityToken: fixture.sourceToken,
      filename: "report.html",
    });
    expect(doc.querySelector("[data-external-open-primary]")).toBeNull();
    await act(async () => button("Preview")!.click());
    await act(async () => button("Reload")!.click());
    await act(settle);
    expect(commands("open_web_viewport")).toHaveLength(1);
    expect(commands("inspect_session_web_viewport").length).toBeGreaterThan(1);
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: token,
        invalid: true,
      });
    });
    await act(settle);
    expect(frame()).toBeNull();
    expect(revokedTokens()).toContain(token);
    expect(commands("open_web_viewport")).toHaveLength(1);
    expect(button("Save a copy")).toBeUndefined();
    await view.unmount();
  });

  test("separate session openings of one HTML file retire independently", async () => {
    reset();
    const view = await render({ session: true, twoSession: true });
    const urls = [...doc.querySelectorAll("iframe")].map((frame) =>
      frame.getAttribute("src"),
    );
    expect(new Set(urls).size).toBe(2);
    const [first, second] = servedTokens();
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: first,
        invalid: true,
      });
    });
    await act(settle);
    expect(doc.querySelectorAll("iframe")).toHaveLength(1);
    expect(revokedTokens()).toContain(first);
    expect(revokedTokens()).not.toContain(second);
    expect(servedTokens()).toHaveLength(2);
    await view.unmount();
    expect(revokedTokens()).toContain(second);
  });

  test("session issue arriving after close revokes that opening without raw admission", async () => {
    let finish = () => {};
    reset({
      serveGate: new Promise<void>((resolve) => {
        finish = resolve;
      }),
    });
    const view = await render({ session: true });
    await view.unmount();
    await act(async () => finish());
    await act(settle);
    expect(revokedTokens()).toEqual([`token-${served}`]);
    expect(commands("inspect_session_web_viewport")).toHaveLength(0);
  });

  test("session retirement before subscription never silently acquires a new source", async () => {
    reset({ invalidBeforeSubscribe: true });
    const view = await render({ session: true });
    expect(commands("open_web_viewport")).toHaveLength(1);
    expect(frame()).toBeNull();
    expect(revokedTokens()).toContain(`token-${served}`);
    await view.unmount();
  });

  test("invalidation between issue and listener installation reacquires a fresh viewport", async () => {
    reset({ invalidBeforeSubscribe: true });
    const view = await render();
    expect(servedTokens()).toHaveLength(2);
    expect(revokedTokens()).toContain(servedTokens()[0]);
    expect(frame()?.getAttribute("src")).toBe(
      `http://127.0.0.1:${4000 + served}/report.html`,
    );
    await view.unmount();
  });

  test("a theme change comes into the page and reloads it", async () => {
    reset();
    const view = await render();
    await loadFrame();
    const page = frame();
    await act(async () => {
      doc.documentElement.className = "dark";
    });
    await act(settle);
    expect(commands("set_web_viewport_theme").at(-1)?.args).toEqual({
      capabilityToken: `token-${served}`,
      theme: "dark",
    });
    expect(frame() !== page).toBe(true);
    expect(skeleton()).toBeNull();
    doc.documentElement.className = "light";
    await view.unmount();
  });

  test("revokes its serving when it closes", async () => {
    reset();
    const view = await render();
    const token = `token-${served}`;
    expect(commands("revoke_web_viewport").length).toBe(0);
    await view.unmount();
    expect(commands("revoke_web_viewport").map((call) => call.args)).toEqual([
      { capabilityToken: token },
    ]);
  });

  const servedTokens = () =>
    calls
      .filter((call) => call.command === "open_web_viewport")
      .map((_, index, all) => `token-${served - all.length + index + 1}`);
  const revokedTokens = () =>
    commands("revoke_web_viewport").map((call) => call.args.capabilityToken);

  test("keeps one serving under StrictMode and none after it closes", async () => {
    reset();
    const view = await render({ strict: true });
    // StrictMode runs the effect twice: the first serving is revoked.
    expect(servedTokens().length).toBe(2);
    const open = servedTokens().filter(
      (token) => !revokedTokens().includes(token),
    );
    expect(open).toEqual([`token-${served}`]);
    expect(frame()!.getAttribute("src")).toBe(
      `http://127.0.0.1:${4000 + served}/report.html`,
    );
    await view.unmount();
    expect([...revokedTokens()].sort()).toEqual([...servedTokens()].sort());
  });

  test("revokes a serving that arrives after the surface closed", async () => {
    let release = () => {};
    reset({ serveGate: new Promise<void>((resolve) => (release = resolve)) });
    const view = await render();
    expect(commands("open_web_viewport").length).toBe(1);
    await view.unmount();
    expect(revokedTokens()).toEqual([]);
    await act(async () => release());
    await act(settle);
    expect(revokedTokens()).toEqual([`token-${served}`]);
  });

  test("shows the source read-only and refuses one past its limit", async () => {
    reset();
    const view = await render();
    await loadFrame();
    await act(async () => button("Source")!.click());
    await act(settle);
    const source = doc.querySelector("[data-source-file]");
    expect(source?.getAttribute("data-source-file")).toBe(
      "reports/report.html",
    );
    expect(source?.textContent).toBe(SOURCE);
    // The page stays loaded out of sight and comes back as it was.
    const page = frame()!;
    expect(page.closest("[hidden]") === null).toBe(false);
    expect(button("Reload") === undefined).toBe(true);
    await act(async () => button("Preview")!.click());
    expect(frame()).toBe(page);
    expect(page.closest("[hidden]")).toBeNull();
    expect(skeleton()).toBeNull();
    expect(doc.querySelector("[data-source-file]")).toBeNull();
    await view.unmount();

    reset({ sizeBytes: 2_000_001 });
    const large = await render();
    await act(async () => button("Source")!.click());
    await act(settle);
    expect(
      doc.body.textContent?.includes("The source is too large to show"),
    ).toBe(true);
    expect(commands("content-source-fetch").length).toBe(0);
    await large.unmount();
  });

  test("a terminal web invalidation clears raw source and discards a delayed inspection", async () => {
    reset();
    const view = await render();
    await loadFrame();
    await act(async () => button("Source")!.click());
    await act(settle);
    expect(doc.querySelector("[data-source-file]")?.textContent).toBe(SOURCE);
    const oldToken = `token-${served}`;
    let releaseInspection = () => {};
    let releaseServing = () => {};
    fixture.inspectGate = new Promise<void>((resolve) => {
      releaseInspection = resolve;
    });
    fixture.sourceToken = "delayed-old";
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: oldToken,
        invalid: false,
      });
    });
    fixture.inspectGate = null;
    fixture.sourceToken = "fresh-source";
    fixture.generation = "fresh";
    fixture.serveGate = new Promise<void>((resolve) => {
      releaseServing = resolve;
    });
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: oldToken,
        invalid: true,
      });
      releaseInspection();
    });
    await act(settle);
    expect(doc.querySelector("[data-source-file]")).toBeNull();
    expect(
      commands("content_source_revoke").some(
        (call) => call.args.capabilityToken === "delayed-old",
      ),
    ).toBe(true);
    fixture.sourceBytes = new TextEncoder().encode("<p>Fresh</p>");
    await act(async () => releaseServing());
    await act(settle);
    expect(doc.querySelector("[data-source-file]")?.textContent).toBe(
      "<p>Fresh</p>",
    );
    await view.unmount();
  });

  test("shows the source in the encoding of its page", async () => {
    const text = "<title>Привет</title>";
    const utf16 = new Uint8Array([
      0xff,
      0xfe,
      ...[...text].flatMap((char) => {
        const unit = char.charCodeAt(0);
        return [unit & 0xff, unit >> 8];
      }),
    ]);
    const cp1251 = new Uint8Array([
      ...new TextEncoder().encode("<title>"),
      0xcf,
      0xf0,
      0xe8,
      0xe2,
      0xe5,
      0xf2,
      ...new TextEncoder().encode("</title>"),
    ]);
    for (const [encoding, bytes] of [
      ["windows-1251", cp1251],
      ["utf-16le", utf16],
      // A label the Encoding Standard does not know reads as UTF-8.
      ["x-unknown", new TextEncoder().encode(text)],
    ] as const) {
      reset({ encoding, sourceBytes: bytes, sizeBytes: bytes.length });
      const view = await render();
      await act(async () => button("Source")!.click());
      await act(settle);
      expect([
        encoding,
        doc.querySelector("[data-source-file]")?.textContent,
      ]).toEqual([encoding, text]);
      await view.unmount();
    }
  });

  test("a remote HTML viewer uses its project source and old peer displays capability refusal without local actions", async () => {
    const project = 'svode-remote:["host","copy"]';
    reset();
    const view = await render({ project });
    expect(commands("open_web_viewport")[0].args).toEqual({
      source: {
        kind: "project",
        profile: "html",
        projectPath: project,
        spaceId: null,
        targetPath: "reports/report.html",
      },
      theme: "light",
    });
    expect(frame()).not.toBeNull();
    expect(doc.querySelector("[data-external-open-primary]")).toBeNull();
    await view.unmount();
    reset({
      serveFailure: {
        class: "remote_capability_unavailable",
        update_host: true,
      },
    });
    const unsupported = await render({ project });
    expect(frame()).toBeNull();
    expect(doc.body.textContent).toContain("Update Svode on the host.");
    expect(button("Save a copy")).toBeUndefined();
    expect(doc.querySelector("[data-external-open-primary]")).toBeNull();
    await unsupported.unmount();
  });

  test("Save a copy uses the raw HTML descriptor, not the viewport, and cancels exact pending work", async () => {
    const project = 'svode-remote:["host","copy"]';
    for (const main of [false, true]) {
      let finish!: (outcome: "saved" | "cancelled") => void;
      reset({
        saveGate: new Promise((resolve) => {
          finish = resolve;
        }),
      });
      const view = await render({ project, main });
      const control = button("Save a copy")!;
      expect(
        control.closest(main ? "[data-main-header]" : "[data-peek-top-bar]"),
      ).not.toBeNull();
      await act(async () => {
        control.click();
        await settle();
      });
      const args = commands("save_content_copy")[0].args;
      expect(args).toMatchObject({
        capabilityToken: fixture.sourceToken,
        filename: "report.html",
      });
      expect(args.capabilityToken).not.toBe(`token-${served}`);
      expect(Object.keys(args).sort()).toEqual([
        "attemptId",
        "capabilityToken",
        "filename",
        "locale",
      ]);
      expect(commands("save_content_copy")).toHaveLength(1);
      await act(async () => {
        button("Cancel saving copy")!.click();
        await settle();
      });
      expect(commands("cancel_content_copy")[0].args).toEqual({
        attemptId: args.attemptId,
      });
      await act(async () => {
        finish("cancelled");
        await settle();
      });
      expect(button("Save a copy")).toBeDefined();
      await view.unmount();
    }
  });

  test("closing a pending Save a copy cancels it without a new request", async () => {
    let finish!: (outcome: "saved" | "cancelled") => void;
    reset({
      saveGate: new Promise((resolve) => {
        finish = resolve;
      }),
    });
    const view = await render();
    await act(async () => {
      button("Save a copy")!.click();
      await settle();
    });
    const id = commands("save_content_copy")[0].args.attemptId;
    await view.unmount();
    expect(commands("cancel_content_copy").at(-1)?.args).toEqual({
      attemptId: id,
    });
    await act(async () => {
      finish("cancelled");
      await settle();
    });
    expect(commands("save_content_copy")).toHaveLength(1);
  });

  test("a refreshed source retires its old save and never retries automatically", async () => {
    let finish!: (outcome: "saved" | "cancelled") => void;
    reset({
      saveGate: new Promise((resolve) => {
        finish = resolve;
      }),
    });
    const view = await render();
    await act(async () => {
      button("Save a copy")!.click();
      await settle();
    });
    const first = commands("save_content_copy")[0].args;
    fixture.sourceToken = "new-raw-source";
    fixture.generation = "g2";
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: `token-${served}`,
      });
      await settle();
    });
    expect(commands("cancel_content_copy").at(-1)?.args).toEqual({
      attemptId: first.attemptId,
    });
    expect(button("Save a copy")).toBeDefined();
    await act(async () => {
      finish("cancelled");
      await settle();
    });
    expect(commands("save_content_copy")).toHaveLength(1);
    fixture.saveGate = undefined;
    await act(async () => {
      button("Save a copy")!.click();
      await settle();
    });
    expect(commands("save_content_copy")).toHaveLength(2);
    expect(commands("save_content_copy")[1].args.capabilityToken).toBe(
      "new-raw-source",
    );
    await view.unmount();
  });

  test("names every refusal and keeps Open with", async () => {
    for (const [kind, text] of [
      ["symlink", "The file is a symbolic link."],
      ["path_unresolved", "The path can't be resolved"],
      ["source_inaccessible", "The file can't be read."],
      ["resource_limit", "The file is larger than 16 MiB."],
      ["unsupported_format", "The file isn't an HTML file."],
    ] as const) {
      reset({ serveFailure: { kind, message: kind } });
      const view = await render();
      expect(frame()).toBeNull();
      expect(doc.body.textContent?.includes("The page can't be shown")).toBe(
        true,
      );
      expect(doc.body.textContent?.includes(text)).toBe(true);
      expect(
        doc.querySelectorAll("[data-external-open-primary]").length >= 2,
      ).toBe(true);
      // Only a refusal by size still offers the source, within its own limit.
      expect(Boolean(button("Source"))).toBe(kind === "resource_limit");
      await view.unmount();
    }
  });

  test("a missing file, also one deleted while open, replaces the page", async () => {
    reset({ serveFailure: { kind: "source_missing", message: "missing" } });
    const missing = await render();
    expect(doc.body.textContent?.includes("File not found")).toBe(true);
    expect(doc.body.textContent?.includes("reports/report.html")).toBe(true);
    expect(frame()).toBeNull();
    await missing.unmount();

    reset();
    const view = await render();
    await loadFrame();
    fixture.inspectFailure = { kind: "source_missing", message: "missing" };
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: `token-${served}`,
      });
    });
    await act(settle);
    expect(doc.body.textContent?.includes("File not found")).toBe(true);
    expect(frame()).toBeNull();
    // The file is back.
    fixture.inspectFailure = null;
    await act(async () => {
      await view.emit("content:web-changed", {
        capabilityToken: `token-${served}`,
      });
    });
    await act(settle);
    expect(frame() === null).toBe(false);
    await view.unmount();
  });

  test("the main area gets the tools in its header, without Expand", async () => {
    reset();
    const view = await render({ main: true });
    const header = doc.querySelector("[data-main-header]")!;
    expect(header.textContent?.includes("reports / report.html")).toBe(true);
    expect(header.querySelector('[aria-label="View"]') === null).toBe(false);
    expect(button("Expand") === undefined).toBe(true);
    expect(button("Close") === undefined).toBe(true);
    expect(frame() === null).toBe(false);
    await view.unmount();
  });

  test("Expand opens the document in the main area", async () => {
    reset();
    let expanded = 0;
    const view = await render({ onOpenFullPage: () => (expanded += 1) });
    await act(async () => button("Expand")!.click());
    expect(expanded).toBe(1);
    await view.unmount();
  });
}
