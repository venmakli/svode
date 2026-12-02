import { expect, mock, test } from "bun:test";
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
    const opened: string[] = [];
    const routes: string[] = [];
    const loadRootSpaces = async () => [];
    mock.module("@/features/space", () => ({
      useSpace: (
        select: (state: { loadRootSpaces: typeof loadRootSpaces }) => unknown,
      ) => select({ loadRootSpaces }),
      useSpaceActions: () => ({
        openRoot: async (key: string) => {
          opened.push(key);
          return true;
        },
      }),
    }));
    mock.module("@tanstack/react-router", () => ({
      useNavigate:
        () =>
        ({ to }: { to: string }) =>
          routes.push(to),
    }));
    const { MachinesSection } = await import("./machines-section");
    const root = createRoot(document.getElementById("app")!);
    const attempts: {
      id: string;
      address: string;
      send: (event: SshInspectionEventDto) => void;
    }[] = [];
    const answers: unknown[] = [];
    const cancellations: string[] = [];
    const actions: unknown[] = [];
    let pick: string | null = null;
    const saved: { machine: { id: string; name: string }; address: string }[] =
      [];
    const savedAttempts: unknown[] = [];
    mockNativeIpc((command, payload) => {
      if (command === "ssh_inspect_start") {
        const { attemptId, address, events } = payload as {
          attemptId: string;
          address: string;
          events: { onmessage: (event: SshInspectionEventDto) => void };
        };
        attempts.push({ id: attemptId, address, send: events.onmessage });
        if ((payload as Record<string, unknown>).savedMachine)
          savedAttempts.push((payload as Record<string, unknown>).savedMachine);
      } else if (command === "ssh_saved_machines") {
        return saved;
      } else if (command === "ssh_inspect_answer") {
        answers.push(payload);
      } else if (command === "ssh_inspect_action") {
        actions.push(payload);
      } else if (command === "plugin:dialog|open") {
        return pick;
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
    const view = {
      viewId: "view",
      clientVersion: "0.0.11",
      clientTooOld: false,
      pendingUpdate: false,
      canConnect: false,
      offer: null,
      notice: null,
      update: null,
      changeAttempted: false,
    } as const;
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
        ...view,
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
      expect(actions).toEqual([
        {
          attemptId: attempts[2]!.id,
          viewId: "view",
          action: { kind: "refresh" },
        },
      ]);
      await send(2, {
        kind: "inspected",
        ...view,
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
      await send(3, {
        kind: "inspected",
        ...view,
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

      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      const clean = {
        kind: "inspected" as const,
        ...view,
        viewId: "clean",
        supported: true,
        offer: "install" as const,
        report: { ...report, installation: { state: "absent" as const } },
      };
      await send(4, clean);
      expect(document.body.textContent).toContain("Install Svode 0.0.11?");
      expect(document.body.textContent).toContain("~/.svode");
      expect(document.body.textContent).toContain("PATH");
      expect(button("Install Svode").disabled).toBe(true);
      pick = "/client/svode-archive.tar.gz";
      await click("Choose archive…");
      expect(document.body.textContent).toContain(pick);
      expect(button("Install Svode").disabled).toBe(false);
      expect(actions).toHaveLength(1);
      await click("Cancel");
      expect(actions).toHaveLength(1);

      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      await send(5, clean);
      await click("Choose archive…");
      await click("Install Svode");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[5]!.id,
        viewId: "clean",
        action: { kind: "install", archive: pick },
      });
      expect(document.querySelector('[role="status"]')?.textContent).toContain(
        "Delivering and installing",
      );
      await send(5, {
        ...clean,
        viewId: "bad-digest",
        notice: "Archive SHA-256 does not match",
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "SHA-256",
      );
      expect(button("Install Svode").disabled).toBe(true);
      await click("Choose archive…");
      await click("Install Svode");
      const pending = {
        ...view,
        kind: "inspected" as const,
        viewId: "pending",
        pendingUpdate: true,
        supported: true,
        changeAttempted: true,
        report: {
          ...report,
          installation: {
            state: "installed" as const,
            active: { kind: "standalone" as const, version: "0.0.10" },
            pending: {
              id: "candidate",
              candidate: {
                kind: "standalone" as const,
                version: "0.0.11",
                sshBridge: true,
              },
              restarting: false,
              confirmationQueued: false,
              error: null,
            },
          },
        },
        update: {
          work: [
            {
              id: 1,
              kind: "agent_turn" as const,
              agent: "agent-a",
              session: null,
              cwd: "/host/project",
            },
          ],
          updateConfirmation: "candidate:instance/1",
        },
      };
      await send(5, pending);
      expect(document.body.textContent).toContain("Pending update");
      expect(document.body.textContent).toContain(
        "after current work finishes",
      );
      expect(document.body.textContent).not.toContain(
        "No installation or runtime changes",
      );
      await click("Update now");
      expect(document.body.textContent).toContain("agent-a");
      expect(document.body.textContent).toContain("/host/project");
      const beforeConfirm = actions.length;
      await click("Cancel");
      expect(actions).toHaveLength(beforeConfirm);
      await click("Update now");
      await click("Interrupt work and update");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[5]!.id,
        viewId: "pending",
        action: {
          kind: "confirm_update",
          confirmation: "candidate:instance/1",
        },
      });
      await send(5, {
        ...pending,
        viewId: "stale",
        notice: "The work changed",
        update: { work: [], updateConfirmation: null },
      });
      expect(document.body.textContent).toContain("The work changed");
      expect(
        [...document.querySelectorAll("button")].some(
          (button) => button.textContent === "Update now",
        ),
      ).toBe(false);
      await click("Check work");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[5]!.id,
        viewId: "stale",
        action: { kind: "update_status" },
      });
      await send(5, {
        ...clean,
        offer: null,
        viewId: "installed",
        changeAttempted: true,
        report: {
          ...report,
          installation: {
            state: "installed",
            active: { kind: "standalone", version: "0.0.11", sshBridge: true },
            pending: null,
          },
        },
      });
      expect(document.body.textContent).toContain("Standalone Svode 0.0.11");
      await click("Close");

      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      await send(6, clean);
      await click("Choose archive…");
      await click("Install Svode");
      const acceptedActions = actions.length;
      await send(6, {
        kind: "failed",
        code: "INSTALL_OUTCOME_UNKNOWN",
        message: "Installation result unknown. Inspect before retrying.",
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "Inspect before retrying",
      );
      await click("Retry");
      expect(attempts).toHaveLength(8);
      expect(actions).toHaveLength(acceptedActions);
      await send(7, {
        ...clean,
        offer: null,
        viewId: "observed-after-loss",
        report: {
          ...report,
          installation: {
            state: "installed",
            active: { kind: "standalone", version: "0.0.11", sshBridge: true },
            pending: null,
          },
        },
      });
      expect(document.body.textContent).toContain("Standalone Svode 0.0.11");
      expect(button("Close")).toBeTruthy();
      expect(actions).toHaveLength(acceptedActions);
      await click("Close");

      // Compatible installation: the host handshake is explicit; its first
      // profile is editable, and the machine stays saved even with no projects.
      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      const bridged = {
        ...view,
        kind: "inspected" as const,
        viewId: "bridge",
        supported: true,
        canConnect: true,
        report: {
          ...report,
          installation: {
            state: "installed" as const,
            active: {
              kind: "standalone" as const,
              version: "0.0.11",
              sshBridge: true,
            },
            pending: null,
          },
        },
      };
      await send(8, bridged);
      await click("Connect");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[8]!.id,
        viewId: "bridge",
        action: { kind: "connect" },
      });
      const machine = {
        id: "00000000-0000-0000-0000-000000000001",
        name: "Host A",
      };
      saved.push({ machine, address: "fixture" });
      await send(8, {
        kind: "profile",
        machine,
        viewId: "profile",
        proposed: { name: "Local Name", email: "local@example.org" },
        notice: null,
      });
      expect(
        (document.getElementById("ssh-owner-name") as HTMLInputElement).value,
      ).toBe("Local Name");
      await fill("ssh-owner-name", "Owner A");
      await submit();
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[8]!.id,
        viewId: "profile",
        action: {
          kind: "confirm_profile",
          profile: { name: "Owner A", email: "local@example.org" },
        },
      });
      await send(8, {
        kind: "projects",
        machine,
        viewId: "empty",
        projects: [],
        notice: null,
      });
      expect(document.body.textContent).toContain("No known projects");
      await click("Choose later");
      expect(document.body.textContent).toContain("Host A");

      await click("Connect");
      expect(savedAttempts).toEqual([machine.id]);
      const known = {
        address: { machineId: machine.id, projectId: "host-proj" },
        path: "/host/project",
      };
      await send(9, {
        kind: "projects",
        machine,
        viewId: "known",
        projects: [known],
        notice: null,
      });
      await fill("ssh-project-path", "/host/path/typed-by-user");
      await submit();
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[9]!.id,
        viewId: "known",
        action: {
          kind: "select_project",
          selection: { kind: "path", path: "/host/path/typed-by-user" },
        },
      });
      await send(9, {
        kind: "projects",
        machine,
        viewId: "retry-project",
        projects: [known],
        notice: "The folder is not a project.",
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "not a project",
      );
      await click("/host/project");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[9]!.id,
        viewId: "retry-project",
        action: {
          kind: "select_project",
          selection: { kind: "registered", address: known.address },
        },
      });
      const key =
        'svode-remote:["00000000-0000-0000-0000-000000000001","host-proj"]';
      await send(9, { kind: "project_ready", key });
      expect(opened).toEqual([key]);
      expect(routes).toEqual(["/space"]);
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
