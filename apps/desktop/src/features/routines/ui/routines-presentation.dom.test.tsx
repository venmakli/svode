import { expect, test } from "bun:test";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

import type { AgentActorOptionsState } from "@/features/actors/agent-reference";
import {
  EMPTY_COLLECTION_QUERY,
  CollectionPresentationShell,
} from "@/features/collection";

import type { RoutineItem } from "../model/types";
import {
  createRoutinesPresentation,
  type RoutinePresentationActions,
} from "./routines-presentation";

const executors: AgentActorOptionsState = {
  ambiguous: [],
  error: null,
  incomplete: false,
  loading: false,
  options: [
    {
      description: null,
      label: "Documentation Agent",
      ownerLabel: "Project",
      value: "agent:01arz3ndektsv4rrffq69g5fav",
    },
  ],
};
const scheduled: RoutineItem = {
  definition: {
    action: {
      executor: "agent:01arz3ndektsv4rrffq69g5fav",
      type: "run_agent",
    },
    body: "Review changes.",
    description: "Review the current owner.",
    enabled: false,
    name: "Daily summary",
    trigger: {
      cron: "0 9 * * *",
      missedRuns: "skip",
      timeBasis: { mode: "fixed", timezone: "Asia/Novosibirsk" },
      type: "schedule",
    },
  },
  definitionPath: ".routines/daily-summary.md",
  description: "Review the current owner.",
  diagnostics: [],
  filename: "daily-summary.md",
  fingerprint: "fingerprint:summary",
  id: "routine:summary",
  routineId: "routine:summary",
  lastRun: null,
  lastRunAt: null,
  lastRunOrigin: null,
  nextRunAt: null,
  name: "Daily summary",
  valid: true,
};

test("routine enabled Switch is single-flight and does not open the item", async () => {
  const dom = new JSDOM(
    "<!doctype html><html><body><div id=app></div></body></html>",
    { pretendToBeVisual: true, url: "http://localhost/" },
  );
  const restoreGlobals = installDomGlobals(dom);
  const root = createRoot(dom.window.document.getElementById("app")!);
  const activations: string[] = [];
  const updates: Array<{ enabled: boolean; itemId: string }> = [];
  let rejectUpdate!: (reason: Error) => void;
  const updateResult = new Promise<void>((_resolve, reject) => {
    rejectUpdate = reject;
  });
  const actions: RoutinePresentationActions = {
    createState: { status: "idle" },
    getDeleteState: () => ({ status: "idle" }),
    getDefinitionEditState: () => ({ status: "idle" }),
    getEnabledState: () => ({ status: "idle" }),
    getRunState: () => ({ status: "idle" }),
    onOpenSession: () => undefined,
    onAdd: () => undefined,
    onDelete: () => undefined,
    onEnabledChange: async (item, enabled) => {
      updates.push({ enabled, itemId: item.id });
      await updateResult;
    },
    onRun: async () => undefined,
    writeDefinition: async () => undefined,
  };
  const presentation = createRoutinesPresentation({
    ownership: { collection: null, space: "Project" },
    executors,
    actions,
    onActivate: (item) => {
      activations.push(item.id);
    },
    state: { phase: "ready", items: [scheduled] },
  });

  try {
    await act(async () => {
      root.render(
        <CollectionPresentationShell
          instanceKey="routines:space:root"
          presentation={presentation}
          query={EMPTY_COLLECTION_QUERY}
          onQueryChange={() => undefined}
        />,
      );
    });

    const switchControl = dom.window.document.querySelector<HTMLButtonElement>(
      '[role="switch"][aria-label="Enabled: Daily summary"]',
    )!;
    const row = dom.window.document.querySelector<HTMLElement>(
      '[data-collection-row="routine:summary"]',
    )!;
    const title = Array.from(row.querySelectorAll("span")).find(
      (element) => element.textContent === "Daily summary",
    )!;

    expect(switchControl.getAttribute("data-size")).toBe("sm");
    expect(switchControl.getAttribute("aria-checked")).toBe("false");
    await act(async () => switchControl.focus());
    expect(dom.window.document.activeElement).toBe(switchControl);

    await act(async () => {
      switchControl.click();
      switchControl.click();
      await Promise.resolve();
    });

    expect(updates).toEqual([{ enabled: true, itemId: "routine:summary" }]);
    expect(activations).toEqual([]);
    expect(switchControl.disabled).toBe(true);
    expect(switchControl.getAttribute("aria-checked")).toBe("false");

    await act(async () => {
      rejectUpdate(new Error("save failed"));
      await updateResult.catch(() => undefined);
      await Promise.resolve();
    });

    expect(switchControl.disabled).toBe(false);
    expect(switchControl.getAttribute("aria-checked")).toBe("false");
    expect(dom.window.document.body.textContent?.includes("save failed")).toBe(
      true,
    );

    await act(async () => {
      title.dispatchEvent(
        new dom.window.MouseEvent("click", { bubbles: true }),
      );
    });
    expect(activations).toEqual([scheduled.id]);
  } finally {
    await act(async () => root.unmount());
    restoreGlobals();
    dom.window.close();
  }
});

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
