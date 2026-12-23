import { expect, test } from "bun:test";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import * as m from "@/paraglide/messages.js";

import {
  clearNativeMocks,
  emitNativeTestEvent,
  mockNativeIpc,
} from "@/platform/native/testing";

import { routineErrorMessage, useRoutineCatalog } from "./use-routine-catalog";

const owner = {
  ownerKind: "registered_space" as const,
  ownerPath: "/repo",
  projectPath: "/project",
  spaceId: "root",
  spacePath: "/repo",
};

test("owner invalidation and reconnection reread the original turn from the server", async () => {
  const dom = createDom();
  const restoreGlobals = installDomGlobals(dom);
  const calls: string[] = [];
  let active = true;
  function catalog() {
    return {
      ...snapshot(active ? "two" : "three"),
      routines: [
        {
          routineId: "routine:review",
          diagnostics: [],
          lastRun: {
            active,
            routineRunId: "original",
            launchId: "launch",
            agentSessionId: "catalog",
            sourceSessionId: "session",
            failure: active ? null : "agent",
          },
        },
      ],
    };
  }
  mockNativeIpc(
    (command) => {
      calls.push(command);
      if (command === "routines_list") return snapshot("one");
      if (command === "routines_refresh") return catalog();
      throw new Error(`Unexpected command: ${command}`);
    },
    { shouldMockEvents: true },
  );
  const root = createRoot(dom.window.document.getElementById("app")!);

  try {
    await act(async () => {
      root.render(<Harness />);
      await nextTurn();
      await nextTurn();
    });
    expect(
      dom.window.document.querySelector("[data-fingerprint]")?.textContent,
    ).toBe("one");

    await act(async () => {
      await emitNativeTestEvent("routines:invalidated", {
        ownerKind: "project",
        ownerPath: "/other",
        projectPath: "/project",
        spacePath: "/repo",
      });
      await emitNativeTestEvent("agent-actors:invalidated", {
        projectPath: "/project",
        ownerPath: "/project",
      });
      await waitForDebounce();
    });
    expect(
      calls.filter((command) => command === "routines_refresh").length,
    ).toBe(0);

    await act(async () => {
      await emitNativeTestEvent("routines:invalidated", {
        ownerKind: "project",
        ownerPath: "/project",
        projectPath: "/project",
        spacePath: "/repo",
      });
      await waitForDebounce();
    });
    expect(
      calls.filter((command) => command === "routines_refresh").length,
    ).toBe(1);
    expect(
      dom.window.document.querySelector("[data-fingerprint]")?.textContent,
    ).toBe("two");
    const run = () =>
      dom.window.document
        .querySelector("[data-fingerprint]")
        ?.getAttribute("data-run");
    expect(run()).toBe("original:active");
    active = false;
    await act(async () => {
      await emitNativeTestEvent("runtime:refresh", {
        projectPath: owner.projectPath,
        spaces: [owner.spacePath],
      });
      await waitForDebounce();
    });
    expect(run()).toBe("original:agent");
    expect(calls).not.toContain("routines_dispatch_manual");
  } finally {
    await act(async () => root.unmount());
    clearNativeMocks();
    restoreGlobals();
    dom.window.close();
  }
});

test("a typed host catalog refusal is shown and Retry rereads the same owner", async () => {
  const dom = createDom();
  const restoreGlobals = installDomGlobals(dom);
  mockNativeIpc(
    (command) => {
      if (command === "routines_list") {
        throw {
          class: "operation",
          code: "source_stale",
          evidence: { kind: "source_stale", message: "The owner changed" },
        };
      }
      if (command === "routines_refresh") return snapshot("recovered");
      throw new Error(`Unexpected command: ${command}`);
    },
    { shouldMockEvents: true },
  );
  const root = createRoot(dom.window.document.getElementById("app")!);

  try {
    await act(async () => {
      root.render(<Harness />);
      await nextTurn();
      await nextTurn();
    });
    expect(dom.window.document.querySelector("[data-error]")?.textContent).toBe(
      "The owner changed",
    );
    await act(async () => {
      dom.window.document.querySelector<HTMLButtonElement>("button")?.click();
      await nextTurn();
      await nextTurn();
    });
    expect(
      dom.window.document.querySelector("[data-fingerprint]")?.textContent,
    ).toBe("recovered");
  } finally {
    await act(async () => root.unmount());
    clearNativeMocks();
    restoreGlobals();
    dom.window.close();
  }
});

test("routine errors retain existing string and typed local backend messages", () => {
  expect(routineErrorMessage("local error")).toBe("local error");
  expect(routineErrorMessage(new Error("connection lost"))).toBe(
    "connection lost",
  );
  expect(
    routineErrorMessage({ kind: "io", message: "Could not read owner" }),
  ).toBe("Could not read owner");
  expect(String(routineErrorMessage({ class: "address_denied" }))).toBe(
    String(m.routines_owner_address_denied()),
  );
});

function Harness() {
  const { state, refresh } = useRoutineCatalog(owner);
  if (state.phase === "blocking_error") {
    return (
      <>
        <span data-error>{state.error}</span>
        <button onClick={() => void refresh()}>Retry</button>
      </>
    );
  }
  const run = state.phase === "ready" ? state.snapshot.items[0]?.lastRun : null;
  return (
    <span
      data-fingerprint
      data-run={
        run
          ? run.routineRunId + ":" + (run.active ? "active" : run.failure)
          : undefined
      }
    >
      {state.phase === "ready"
        ? state.snapshot.catalogFingerprint
        : state.phase}
    </span>
  );
}

function snapshot(catalogFingerprint: string) {
  return {
    catalogFingerprint,
    diagnostics: [],
    owner: { kind: "project", ownerPath: "/project", spaceId: "root" },
    refreshedAt: "2026-08-19T00:00:00.000Z",
    routines: [],
  };
}

function createDom() {
  return new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost/" },
  );
}

function nextTurn() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function waitForDebounce() {
  return new Promise((resolve) => setTimeout(resolve, 160));
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    CustomEvent: dom.window.CustomEvent,
    DOMRect: dom.window.DOMRect,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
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
