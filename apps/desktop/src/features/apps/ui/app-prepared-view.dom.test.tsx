import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, StrictMode } from "react";
import { JSDOM } from "jsdom";
import type { AppManifestInspection, AppOwner } from "../model/types";

if (process.env.SVODE_PREPARED_APP_DOM !== "1") {
  test("prepared App view DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PREPARED_APP_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    {
      pretendToBeVisual: true,
      url: "http://localhost/",
    },
  );
  installDomGlobals(dom);
  const { createRoot } = await import("react-dom/client");
  const { mockNativeIpc, clearNativeMocks } =
    await import("@/platform/native/testing");
  const { setActiveHostOwnedProject } =
    await import("@/platform/runtime/copy-address");
  const { TooltipProvider } = await import("@/components/ui/tooltip");
  const { AppSurface } = await import("./app-surface");
  const { setLocale } = await import("@/paraglide/runtime");
  setLocale("en", { reload: false });
  setActiveHostOwnedProject("/selected-alias");

  const calls: Record<string, unknown>[] = [];
  const leases = new Map<string, string>();
  const retired: string[] = [];
  let next = 0;
  let blocked = false;
  let publish: ((notice: unknown) => void) | undefined;
  let heldOpen: ((reply: unknown) => void) | undefined;
  let deferControl = false;
  let finishControl: (() => void) | undefined;
  const url = "http://127.0.0.1:43001";
  const process = {
    managed: true,
    hasSetup: true,
    logs: { stdout: "same PID", stderr: "" },
  };
  function inspection(owner: string): AppManifestInspection {
    const ownerDirectory = `/selected-alias/notes/${owner}`;
    if (owner === "site")
      return {
        status: "ready",
        runtimeType: "static",
        ownerDirectory,
        viewportUrl: "http://127.0.0.1:42001/index.html",
        capabilityToken: "static-source",
      };
    if (owner === "url")
      return {
        status: "ready",
        runtimeType: "url",
        ownerDirectory,
        viewportUrl: "https://example.invalid",
      };
    if (owner === "blocked" && blocked)
      return {
        status: "unavailable",
        runtimeType: "process",
        ownerDirectory,
        reason: "missing_app_variables",
        browserUrl: url,
        process: { ...process, managed: false },
        missingVariables: [{ entryName: "TOKEN", referenceName: "TOKEN" }],
      };
    return {
      status: "ready",
      runtimeType: "process",
      ownerDirectory,
      viewportUrl: url,
      process,
    };
  }

  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const input = args as {
        request: Record<string, unknown>;
        channel?: { onmessage: (notice: unknown) => void };
      };
      const request = input.request;
      if (request.type === "connect_signals") {
        publish = input.channel?.onmessage;
        return 1;
      }
      if (
        request.type === "set_signal_interest" ||
        request.type === "validate_web_viewport" ||
        request.operation === "watch_space" ||
        request.operation === "unwatch_space"
      )
        return null;
      calls.push(request);
      if (request.type === "open_local_app_view") {
        const target = request.target as {
          projectPath: string;
          spaceId: string;
          ownerPath: string;
        };
        expect(target.projectPath).toBe("/selected-alias");
        expect(target.spaceId).toBe("notes");
        const viewerToken = `viewer-${++next}`;
        leases.set(viewerToken, target.ownerPath);
        const reply = { viewerToken, inspection: inspection(target.ownerPath) };
        if (target.ownerPath === "slow")
          return new Promise((resolve) => {
            heldOpen = () => resolve(reply);
          });
        return reply;
      }
      const token = request.viewerToken as string;
      if (request.type === "revoke_local_app_view") {
        leases.delete(token);
        retired.push(token);
        return null;
      }
      const owner = leases.get(token);
      expect(owner).toBeDefined();
      if (request.type === "refresh_local_app_view") return inspection(owner!);
      if (request.type === "control_local_app_view") {
        if (deferControl)
          return new Promise((resolve) => {
            finishControl = () =>
              resolve({
                status: "unavailable",
                runtimeType: "process",
                ownerDirectory: `/selected-alias/notes/${owner}`,
                reason: "missing_app_variables",
                browserUrl: url,
                process: { ...process, managed: false },
                missingVariables: [
                  { entryName: "TOKEN", referenceName: "TOKEN" },
                ],
              });
          });
        return request.action === "stop"
          ? {
              status: "unavailable",
              runtimeType: "process",
              ownerDirectory: `/selected-alias/notes/${owner}`,
              reason: "process_stopped",
              browserUrl: url,
              process: { ...process, managed: false },
            }
          : inspection(owner!);
      }
      if (request.type === "open_local_app_browser") {
        expect(request.expectedUrl).toBe(
          owner === "url" ? "https://example.invalid" : url,
        );
        return null;
      }
      if (request.type === "open_local_app_directory") return null;
      throw new Error(`unexpected request ${JSON.stringify(request)}`);
    },
    { rawRuntimeRequests: true },
  );

  const owner = (ownerPath: string): AppOwner => ({
    projectPath: "/selected-alias",
    spaceId: "notes",
    spacePath: "/selected-alias/notes",
    ownerPath,
  });
  const mounted = createRoot(document.getElementById("app")!);
  const render = async (name: string) => {
    await act(async () => {
      mounted.render(
        <TooltipProvider>
          <AppSurface owner={owner(name)} onOpenVariables={() => undefined} />
        </TooltipProvider>,
      );
      await nextTurn();
    });
    await act(nextTurn);
  };
  const frame = () => document.querySelector("iframe");
  const loaded = async () =>
    act(async () => {
      frame()!.dispatchEvent(new dom.window.Event("load", { bubbles: true }));
      await nextTurn();
    });
  const click = (label: string) =>
    act(async () => {
      document
        .querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`)!
        .click();
      await nextTurn();
      await nextTurn();
    });
  const commands = (type: string) =>
    calls.filter((request) => request.type === type);
  const signal = (phase: string) =>
    act(async () => {
      publish?.({
        name: "runtime:connection",
        payload: {
          projectPath: "/selected-alias",
          status: { phase, machineName: "Local" },
        },
      });
      await nextTurn();
      await nextTurn();
    });

  test("prepared process opening, status, native controls, reload, reconnect and retarget keep exact lease", async () => {
    await render("process");
    expect(frame()?.getAttribute("src")).toBe(url);
    expect(commands("open_local_app_view")).toHaveLength(1);
    expect(commands("open_local_app_view")[0]?.opening).toBe(true);
    const first = "viewer-1";
    const firstFrame = frame();
    await loaded();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 1050));
      await nextTurn();
    });
    expect(
      commands("refresh_local_app_view").some(
        (request) => request.viewerToken === first && request.mode === "status",
      ),
    ).toBe(true);
    expect(commands("open_local_app_view")).toHaveLength(1);
    expect(frame()).toBe(firstFrame);
    await click("Open in browser");
    expect(commands("open_local_app_browser").at(-1)?.viewerToken).toBe(first);
    await click("Show files");
    expect(commands("open_local_app_directory").at(-1)?.viewerToken).toBe(
      first,
    );
    await click("Reload page");
    expect(commands("refresh_local_app_view").at(-1)?.mode).toBe("reconcile");
    expect(frame()).not.toBe(firstFrame);
    expect(commands("control_local_app_view")).toHaveLength(0);
    await loaded();
    await click("Restart process");
    expect(commands("control_local_app_view").at(-1)).toEqual({
      type: "control_local_app_view",
      viewerToken: first,
      action: "restart",
    });
    // A host signal emitted by a still-pending explicit control must not
    // replace its terminal Variables blocker with passive not-running facts.
    await loaded();
    deferControl = true;
    await click("Restart process");
    const readsBefore = commands("refresh_local_app_view").length;
    await act(async () => {
      publish?.({
        name: "app-process:changed",
        payload: {
          projectPath: "/selected-alias",
          ownerDirectory: "/selected-alias/notes/process",
        },
      });
      await nextTurn();
    });
    expect(commands("refresh_local_app_view")).toHaveLength(readsBefore);
    await act(async () => {
      finishControl?.();
      await nextTurn();
      await nextTurn();
    });
    expect(commands("refresh_local_app_view").at(-1)?.mode).toBe(
      "retry_opening",
    );
    deferControl = false;
    expect(frame()?.getAttribute("src")).toBe(url);
    await signal("disconnected");
    expect(frame()).toBeNull();
    expect(retired).toContain(first);
    await signal("connected");
    expect(frame()?.getAttribute("src")).toBe(url);
    expect(commands("open_local_app_view").at(-1)?.opening).toBe(false);
    const reconnected = `viewer-${next}`;
    // An authoritative "restarted" notice also retires the prior lease
    // even when no intermediate disconnected notice reaches the renderer.
    await signal("restarted");
    expect(retired).toContain(reconnected);
    expect(commands("open_local_app_view").at(-1)?.opening).toBe(false);
    expect(frame()?.getAttribute("src")).toBe(url);
    const restarted = `viewer-${next}`;
    await signal("disconnected");
    expect(retired).toContain(restarted);
    // An actual user Retry of the unavailable opening is distinct from
    // passive reconnection: it may open the same declaration on demand.
    await act(async () => {
      Array.from(document.querySelectorAll("button"))
        .find((button) => button.textContent?.trim() === "Retry")!
        .click();
      await nextTurn();
      await nextTurn();
    });
    expect(commands("open_local_app_view").at(-1)?.opening).toBe(true);
    expect(frame()?.getAttribute("src")).toBe(url);
    const retried = `viewer-${next}`;
    await render("slow");
    expect(retired).toContain(retried);
    expect(frame()).toBeNull();
    const slowToken = `viewer-${next}`;
    await render("url");
    const urlToken = `viewer-${next}`;
    expect(frame()?.getAttribute("src")).toBe("https://example.invalid");
    await act(async () => {
      heldOpen?.(null);
      await nextTurn();
      await nextTurn();
    });
    expect(retired).toContain(slowToken);
    expect(frame()?.getAttribute("src")).toBe("https://example.invalid");
    await loaded();
    await click("Open in browser");
    expect(commands("open_local_app_browser").at(-1)?.viewerToken).toBe(
      urlToken,
    );
    expect(
      document.querySelector('button[aria-label="Stop process"]'),
    ).toBeNull();
    const beforeStrict = next;
    await act(async () => {
      mounted.render(
        <StrictMode>
          <TooltipProvider>
            <AppSurface
              owner={owner("strict")}
              onOpenVariables={() => undefined}
            />
          </TooltipProvider>
        </StrictMode>,
      );
      await nextTurn();
      await nextTurn();
    });
    expect(next - beforeStrict).toBe(2);
    expect(
      commands("open_local_app_view")
        .slice(-2)
        .map((request) => request.opening),
    ).toEqual([true, true]);
    expect(retired).toContain(`viewer-${beforeStrict + 1}`);
    expect(frame()?.getAttribute("src")).toBe(url);
  });

  test("static and Variables-blocked prepared openings use source/intent without a hidden process control", async () => {
    await render("site");
    expect(frame()?.getAttribute("src")).toBe(
      "http://127.0.0.1:42001/index.html",
    );
    expect(frame()?.getAttribute("sandbox")).toContain("allow-scripts");
    await loaded();
    expect(
      document.querySelector('button[aria-label="Open in browser"]'),
    ).toBeNull();
    const staticLease = `viewer-${next}`;
    blocked = true;
    const controlsBefore = commands("control_local_app_view").length;
    await render("blocked");
    expect(retired).toContain(staticLease);
    expect(frame()).toBeNull();
    expect(commands("refresh_local_app_view").at(-1)?.mode).toBe(
      "retry_opening",
    );
    blocked = false;
    await act(async () => {
      publish?.({ name: "app-settings:variables-changed", payload: {} });
      await nextTurn();
      await nextTurn();
    });
    expect(frame()?.getAttribute("src")).toBe(url);
    expect(commands("control_local_app_view")).toHaveLength(controlsBefore);
    const last = `viewer-${next}`;
    await act(async () => mounted.unmount());
    expect(retired).toContain(last);
    setActiveHostOwnedProject(undefined);
    clearNativeMocks();
    dom.window.close();
  });
}

function nextTurn() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CSS: dom.window.CSS ?? { escape: (value: string) => value },
    CustomEvent: dom.window.CustomEvent,
    DOMRect: dom.window.DOMRect,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
    HTMLIFrameElement: dom.window.HTMLIFrameElement,
    IS_REACT_ACT_ENVIRONMENT: true,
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
