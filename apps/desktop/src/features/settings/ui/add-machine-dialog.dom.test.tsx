import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { JSDOM } from "jsdom";
import type { SshInspectionEventDto } from "../api/machine-api";

if (process.env.SVODE_MACHINE_DIALOG_DOM !== "1") {
  test("machine inspection dialog DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_MACHINE_DIALOG_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 20_000);
} else {
  test("explicit host confirmation, hidden secret, cancellation and retry stay in one dialog", async () => {
    const dom = new JSDOM(
      '<!doctype html><html><body><div id="app"></div></body></html>',
      {
        pretendToBeVisual: true,
        url: "http://localhost/",
      },
    );
    const restore = installDomGlobals(dom);
    const { createRoot } = await import("react-dom/client");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const { setLocale } = await import("@/paraglide/runtime.js");
    await setLocale("en", { reload: false });
    const { MachinesSection } = await import("./machines-section");
    const root = createRoot(document.getElementById("app")!);
    const attempts: {
      id: string;
      address: string;
      send: (event: SshInspectionEventDto) => void;
    }[] = [];
    const answers: unknown[] = [];
    const cancellations: string[] = [];
    mockNativeIpc((command, payload) => {
      if (command === "ssh_inspect_start") {
        const { attemptId, address, events } = payload as {
          attemptId: string;
          address: string;
          events: { onmessage: (event: SshInspectionEventDto) => void };
        };
        attempts.push({ id: attemptId, address, send: events.onmessage });
      } else if (command === "ssh_inspect_answer") {
        answers.push(payload);
      } else if (command === "ssh_inspect_cancel") {
        cancellations.push((payload as { attemptId: string }).attemptId);
      } else {
        throw new Error(`unexpected command ${command}`);
      }
      return null;
    });

    const button = (label: string) => {
      const found = [...document.querySelectorAll("button")].find(
        (item) => item.textContent === label,
      );
      if (!found) throw new Error(`Missing button: ${label}`);
      return found;
    };
    const click = async (label: string) => {
      await act(async () => {
        button(label).click();
        await tick();
      });
    };
    const fill = async (id: string, value: string) => {
      await act(async () => {
        const input = document.getElementById(id) as HTMLInputElement;
        Object.getOwnPropertyDescriptor(
          dom.window.HTMLInputElement.prototype,
          "value",
        )!.set!.call(input, value);
        input.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
        await tick();
      });
    };
    const submit = async () => {
      await act(async () => {
        document
          .querySelector("form")!
          .dispatchEvent(
            new dom.window.Event("submit", { bubbles: true, cancelable: true }),
          );
        await tick();
      });
    };
    const send = async (index: number, event: SshInspectionEventDto) => {
      await act(async () => {
        attempts[index]!.send(event);
        await tick();
      });
    };
    const report = {
      account: "fixture",
      operatingSystem: "linux",
      architecture: "x86_64",
    };
    try {
      await act(async () => {
        root.render(<MachinesSection />);
        await tick();
      });
      expect(document.body.textContent).toContain("This computer");
      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      expect(attempts.map((attempt) => attempt.address)).toEqual(["fixture"]);
      expect(document.querySelector('[role="status"]')?.textContent).toContain(
        "fixture",
      );

      await send(0, {
        kind: "prompt",
        id: "host-key",
        promptKind: "confirm",
        text: "Unrecognized host SHA256:fingerprint",
      });
      expect(document.body.textContent).toContain("SHA256:fingerprint");
      expect(document.querySelector('input[type="password"]')).toBeNull();
      expect(document.activeElement?.textContent).toContain(
        "SHA256:fingerprint",
      );
      await click("Confirm");
      expect(answers).toEqual([
        { attemptId: attempts[0]!.id, promptId: "host-key", answer: "yes" },
      ]);

      await send(0, {
        kind: "prompt",
        id: "password",
        promptKind: "secret",
        text: "fixture's password:",
      });
      const secret = document.querySelector('input[type="password"]');
      expect(secret).not.toBeNull();
      expect(document.activeElement).toBe(secret);
      await fill("ssh-response", "fixture-secret");
      await submit();
      expect(answers[1]).toEqual({
        attemptId: attempts[0]!.id,
        promptId: "password",
        answer: "fixture-secret",
      });
      expect(document.querySelector('input[type="password"]')).toBeNull();
      expect(document.body.textContent).not.toContain("fixture-secret");

      await send(0, {
        kind: "prompt",
        id: "factor",
        promptKind: "secret",
        text: "Second factor:",
      });
      await click("Cancel");
      expect(cancellations).toEqual([attempts[0]!.id]);
      expect(document.querySelector('[role="dialog"]')).toBeNull();
      await send(0, {
        kind: "failed",
        code: "SSH_FAILED",
        message: "late attempt",
      });
      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      await send(1, {
        kind: "failed",
        code: "SSH_FAILED",
        message: "HOST IDENTIFICATION HAS CHANGED",
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "HOST IDENTIFICATION HAS CHANGED",
      );
      expect(
        (document.getElementById("ssh-address") as HTMLInputElement).value,
      ).toBe("fixture");
      await click("Retry");
      expect(attempts).toHaveLength(3);

      await send(2, {
        kind: "inspected",
        supported: true,
        report: {
          ...report,
          installation: {
            state: "unknown",
            code: "INVALID_RUNTIME",
            reason: "Cannot verify owner",
          },
        },
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "Cannot verify owner",
      );
      await click("Retry");
      await send(3, {
        kind: "inspected",
        supported: false,
        report: {
          ...report,
          architecture: "aarch64",
          installation: { state: "absent" },
        },
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "not supported",
      );
      expect(document.body.textContent).toContain("linux / aarch64");
      await click("Change address");
      await submit();
      await send(4, {
        kind: "inspected",
        supported: true,
        report: {
          ...report,
          installation: {
            state: "installed",
            active: { kind: "desktop", version: "0.0.8" },
            pending: null,
          },
        },
      });
      expect(document.body.textContent).toContain("Svode Desktop 0.0.8");
      expect(document.body.textContent).toContain(
        "Update Svode Desktop on this machine",
      );
      expect(document.body.textContent).toContain(
        "No installation or runtime changes",
      );
      await click("Close");
      expect(document.querySelector('[role="dialog"]')).toBeNull();
    } finally {
      await act(async () => {
        root.unmount();
        await tick();
      });
      clearNativeMocks();
      restore();
      dom.window.close();
    }
  });
}

function tick() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function installDomGlobals(dom: JSDOM) {
  Object.defineProperty(dom.window, "matchMedia", {
    configurable: true,
    value: () => ({
      addEventListener: () => undefined,
      matches: false,
      removeEventListener: () => undefined,
    }),
  });
  const values: Record<string, unknown> = {
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    CustomEvent: dom.window.CustomEvent,
    DOMRect: dom.window.DOMRect,
    DocumentFragment: dom.window.DocumentFragment,
    Element: dom.window.Element,
    Event: dom.window.Event,
    FocusEvent: dom.window.FocusEvent,
    HTMLElement: dom.window.HTMLElement,
    HTMLButtonElement: dom.window.HTMLButtonElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    MouseEvent: dom.window.MouseEvent,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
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
    IS_REACT_ACT_ENVIRONMENT: true,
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
