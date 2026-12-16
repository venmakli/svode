import { expect, test } from "bun:test";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { emit as emitNativeEvent } from "@/platform/native/events";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { APP_SOURCE_RELOAD_DELAY_MS } from "../hooks/use-app-source-reload";

test("a series of changes in the static App source reloads its iframe once without loading", async () => {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost/" },
  );
  const restoreGlobals = installDomGlobals(dom);
  const commands: string[] = [];
  const inspectedOwners: unknown[] = [];
  mockNativeIpc(
    (command, args) => {
      commands.push(command);
      if (command === "runtime_request") {
        const { request } = args as {
          request:
            | { type: "connect_signals" }
            | { type: "set_signal_interest"; enabled: boolean }
            | { type: "open_local_app_view"; target: unknown }
            | { type: "refresh_local_app_view"; viewerToken: string }
            | { type: "revoke_local_app_view"; viewerToken: string }
            | { type: "validate_web_viewport"; capabilityToken: string }
            | { type: "call"; operation: string; params: unknown };
        };
        if (request.type === "connect_signals") return 1;
        if (request.type === "set_signal_interest") return null;
        if (request.type === "validate_web_viewport") return null;
        if (request.type === "revoke_local_app_view") {
          commands.push(request.type);
          expect(request.viewerToken).toBe("viewer-graph");
          return null;
        }
        if (request.type === "open_local_app_view") {
          inspectedOwners.push(request.target);
          return {
            viewerToken: "viewer-graph",
            inspection: {
              status: "ready",
              ownerDirectory: "/repo/space/graph",
              runtimeType: "static",
              viewportUrl: "http://127.0.0.1:42001/graph.html",
              capabilityToken: "token-graph",
            },
          };
        }
        if (request.type === "refresh_local_app_view") {
          inspectedOwners.push(request.viewerToken);
          return {
            status: "ready",
            ownerDirectory: "/repo/space/graph",
            runtimeType: "static",
            viewportUrl: "http://127.0.0.1:42001/graph.html",
            capabilityToken: "token-graph-2",
          };
        }
        if (
          request.type === "call" &&
          (request.operation === "watch_space" ||
            request.operation === "unwatch_space")
        ) {
          return null;
        }
        throw new Error(`Unexpected runtime request: ${JSON.stringify(request)}`);
      }
      throw new Error(`Unexpected command: ${command}`);
    },
    { shouldMockEvents: true, rawRuntimeRequests: true },
  );
  const [{ TooltipProvider }, { AppSurface }] = await Promise.all([
    import("@/components/ui/tooltip"),
    import("./app-surface"),
  ]);
  const root = createRoot(dom.window.document.getElementById("app")!);
  const document = dom.window.document;
  const sourceChanged = (capabilityToken: string, invalid = false) =>
    act(async () => {
      await emitNativeEvent("content:web-changed", {
        capabilityToken,
        invalid,
      });
      await nextTurn();
    });

  try {
    await act(async () => {
      root.render(
        <TooltipProvider delayDuration={0}>
          <AppSurface
            owner={{
              projectPath: "/repo",
              spaceId: null,
              spacePath: "/repo/space",
              ownerPath: "graph",
            }}
            onOpenVariables={() => undefined}
          />
        </TooltipProvider>,
      );
      await nextTurn();
      await nextTurn();
    });
    const firstFrame = document.querySelector("iframe")!;
    expect(firstFrame.getAttribute("src")).toBe(
      "http://127.0.0.1:42001/graph.html",
    );
    await act(async () => {
      firstFrame.dispatchEvent(new dom.window.Event("load"));
      await nextTurn();
    });
    expect(document.querySelector('[aria-label="Loading App"]')).toBeNull();

    // Another App source and a series still in progress keep the frame.
    await sourceChanged("token-other");
    await wait(APP_SOURCE_RELOAD_DELAY_MS + 50);
    expect(document.querySelector("iframe")).toBe(firstFrame);
    for (let index = 0; index < 3; index += 1) {
      await sourceChanged("token-graph");
      await wait(APP_SOURCE_RELOAD_DELAY_MS / 2);
      expect(document.querySelector("iframe")).toBe(firstFrame);
    }

    await act(() => wait(APP_SOURCE_RELOAD_DELAY_MS));
    const secondFrame = document.querySelector("iframe")!;
    expect(secondFrame === firstFrame).toBe(false);
    expect(secondFrame.getAttribute("src")).toBe(
      "http://127.0.0.1:42001/graph.html",
    );
    // Only the iframe is recreated: no loading state over it, the owner
    // session is not inspected again and its actions stay.
    expect(document.querySelector('[aria-label="Loading App"]')).toBeNull();
    expect(
      document.querySelector('button[aria-label="Reload page"]') === null,
    ).toBe(false);
    expect(inspectedOwners).toEqual([
      { projectPath: "/repo", spaceId: null, ownerPath: "graph" },
    ]);

    await act(() => wait(APP_SOURCE_RELOAD_DELAY_MS * 2));
    expect(document.querySelector("iframe")).toBe(secondFrame);
    await act(async () => {
      document
        .querySelector<HTMLButtonElement>('button[aria-label="Reload page"]')!
        .click();
      await nextTurn();
      await nextTurn();
    });
    const freshFrame = document.querySelector("iframe");
    expect(freshFrame).not.toBe(secondFrame);
    expect(inspectedOwners).toHaveLength(2);
    // A retired root's late invalidation cannot reload another serving.
    await sourceChanged("token-graph", true);
    await act(() => wait(APP_SOURCE_RELOAD_DELAY_MS + 50));
    expect(document.querySelector("iframe")).toBe(freshFrame);
    expect(inspectedOwners).toHaveLength(2);
  } finally {
    await act(async () => {
      root.unmount();
      await nextTurn();
    });
    expect(commands.includes("revoke_local_app_view")).toBe(true);
    clearNativeMocks();
    restoreGlobals();
    dom.window.close();
  }
});

function wait(ms: number) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function nextTurn() {
  return wait(0);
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
