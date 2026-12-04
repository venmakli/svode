import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { JSDOM } from "jsdom";
import type {
  SshInspectionEventDto,
  MachineReportDto,
} from "../api/machine-api";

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
    mock.module("@/components/ui/emoji-picker", () => ({
      EmojiPicker: () => <span />,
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
    const managementAttempts: Record<string, unknown>[] = [];
    const clientOnlyActions: string[] = [];
    let disconnected = false;
    const guarantees = {
      mode: "permanent",
      supervisor: "systemd",
      lastLogout: "no",
      bootStart: "after_login",
      condition: "linger_disabled",
      action: "enable_linger",
    } as const;
    const running: MachineReportDto = {
      phase: "connected",
      diagnostic: null,
      version: "0.0.11",
      compatibility: true,
      guarantees,
      installation: {
        state: "installed",
        active: { kind: "standalone", version: "0.0.11", sshBridge: true },
        pending: null,
      },
      serviceEnabled: true,
      cleanupPending: false,
      connected: true,
      embedded: false,
      lifecycle: {
        instanceId: "instance",
        guarantees,
        stopping: false,
        confirmation: "inventory/1",
        work: [
          {
            id: 1,
            kind: "agent_turn",
            agent: "fixture-agent",
            cwd: "/host/project",
            session: {
              agent: "fixture-agent",
              namespace: "native",
              sessionId: "turn-a",
            },
          },
        ],
      },
    };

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
        if (
          (payload as Record<string, unknown>).machineIntent ||
          (payload as Record<string, unknown>).changeAddress
        )
          managementAttempts.push(payload as Record<string, unknown>);
      } else if (command === "ssh_saved_machines") {
        return saved.map((entry) => ({ ...entry }));
      } else if (command === "ssh_machine_status") {
        if (!(payload as Record<string, unknown>).machineId)
          return {
            ...running,
            embedded: true,
            guarantees: null,
            lifecycle: null,
            installation: null,
            serviceEnabled: null,
            connected: false,
          };
        return disconnected
          ? {
              ...running,
              phase: "disconnected",
              lifecycle: null,
              connected: false,
              guarantees: null,
            }
          : running;
      } else if (command === "ssh_read_owner_profile") {
        if (disconnected) throw new Error("Disconnected");
        return {
          participantId: "fixture-owner",
          revision: "r1",
          profile: { name: "Owner A", email: "local@example.org" },
        };
      } else if (command === "ssh_machine_disconnect") {
        clientOnlyActions.push(command);
        disconnected = true;
      } else if (command === "ssh_machine_forget") {
        clientOnlyActions.push(command);
        saved.splice(0);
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
      const scope =
        document.querySelector('[role="alertdialog"]') ??
        document.querySelector('[role="dialog"]') ??
        document;
      const found = [...scope.querySelectorAll("button")].find(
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
        root.render(
          <MachinesSection
            onProjectReady={async (key) => {
              opened.push(key);
              return true;
            }}
          />,
        );
        await tick();
      });
      expect(document.body.textContent).toContain("This computer");
      await click("Add machine");
      await fill("ssh-address", "fixture");
      await submit();
      expect(attempts.map((attempt) => attempt.address)).toEqual(["fixture"]);
      expect(
        document.querySelector('[role="dialog"] [role="status"]')?.textContent,
      ).toContain("fixture");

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
      expect(
        document.querySelector('[role="dialog"] [role="status"]')?.textContent,
      ).toContain("Delivering and installing");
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
        canProvision: true,
      });
      expect(document.body.textContent).toContain("No known projects");
      await click("New project");
      await fill("remote-project-name", "New host project");
      await fill("remote-project-folder", "/home/host/New");
      await submit();
      expect(actions.at(-1)).toMatchObject({
        viewId: "empty",
        action: {
          kind: "provision_project",
          request: {
            kind: "create",
            name: "New host project",
            path: "/home/host/New",
          },
        },
      });
      await send(8, {
        kind: "projects",
        machine,
        viewId: "create-refused",
        projects: [],
        notice: "Project already exists",
        canProvision: true,
      });
      expect(
        (document.getElementById("remote-project-name") as HTMLInputElement)
          .value,
      ).toBe("New host project");
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "already exists",
      );
      await click("Cancel");
      await click("Choose later");
      expect(document.body.textContent).toContain("Host A");
      const machineHeading = [
        ...document.querySelectorAll<HTMLButtonElement>(
          'button[data-slot="collapsible-trigger"]',
        ),
      ].find((heading) => heading.textContent?.includes("Host A"));
      expect(machineHeading).toBeTruthy();
      await act(async () => {
        machineHeading!.click();
        await tick();
      });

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
        canProvision: true,
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "not a project",
      );
      await click("Clone project");
      await fill("remote-project-url", "https://example.test/repo.git");
      await fill("remote-project-folder", "/same");
      await submit();
      expect(actions.at(-1)).toMatchObject({
        viewId: "retry-project",
        action: {
          kind: "provision_project",
          request: {
            kind: "clone",
            url: "https://example.test/repo.git",
            targetPath: "/same/repo",
          },
        },
      });
      await send(9, {
        kind: "provision_progress",
        phase: "Receiving objects",
        percent: 45,
      });
      expect(
        document
          .querySelector('[role="progressbar"]')
          ?.getAttribute("aria-valuenow"),
      ).toBe("45");
      await send(9, { kind: "provision_connection_lost", machine });
      const count = actions.length;
      await click("Reconnect to check");
      expect(attempts.length).toBe(11);
      const pendingProvision = {
        machineId: machine.id,
        key: { instanceId: "instance", key: "operation" },
        operation: "project_clone",
        path: "/same/repo",
      };
      await send(10, {
        kind: "projects",
        machine,
        viewId: "after-loss",
        projects: [known],
        notice: null,
        canProvision: true,
        pending: [pendingProvision],
      });
      expect(actions.length).toBe(count);
      await click("Check");
      expect(actions.at(-1)).toMatchObject({
        viewId: "after-loss",
        action: { kind: "check_provision", key: pendingProvision.key },
      });
      await send(10, {
        kind: "projects",
        machine,
        viewId: "running-check",
        projects: [known],
        notice: "The project operation is still running on the host.",
        canProvision: true,
        pending: [pendingProvision],
      });
      expect(document.querySelector('[role="alert"]')?.textContent).toContain(
        "still running",
      );
      await click("/host/project");
      expect(actions.at(-1)).toEqual({
        attemptId: attempts[10]!.id,
        viewId: "running-check",
        action: {
          kind: "select_project",
          selection: { kind: "registered", address: known.address },
        },
      });
      const key =
        'svode-remote:["00000000-0000-0000-0000-000000000001","host-proj"]';
      await send(10, { kind: "project_ready", key });
      expect(opened).toEqual([key]);
      expect(document.querySelector('[role="dialog"]')).toBeNull();

      // Machine status is factual and the two OS guarantees are separate.
      expect(document.body.textContent).toContain("Permanent service");
      expect(document.body.textContent).toContain(
        "Continues after last logout",
      );
      expect(document.body.textContent).toContain("After user login");
      expect(document.body.textContent).toContain("systemd linger is disabled");
      await click("Stop runtime");
      expect(managementAttempts.at(-1)).toMatchObject({
        savedMachine: machine.id,
        machineIntent: "stop",
      });
      const stopIndex = attempts.length - 1;
      await send(stopIndex, {
        kind: "manage_machine",
        viewId: "stop-1",
        intent: "stop",
        report: running,
        inventoryChanged: false,
      });
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
        "turn-a",
      );
      await click("Stop runtime");
      expect(actions.at(-1)).toMatchObject({
        viewId: "stop-1",
        action: { kind: "stop_machine", confirmation: "inventory/1" },
      });
      const changed = {
        ...running,
        lifecycle: {
          ...running.lifecycle!,
          confirmation: "inventory/2",
          work: [
            ...running.lifecycle!.work,
            {
              id: 2,
              kind: "operation" as const,
              operation: "save",
              address: { scope: "host" as const },
            },
          ],
        },
      };
      const actionCount = actions.length;
      await send(stopIndex, {
        kind: "manage_machine",
        viewId: "stop-2",
        intent: "stop",
        report: changed,
        inventoryChanged: true,
      });
      expect(actions).toHaveLength(actionCount);
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
        "live work list changed",
      );
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
        "save",
      );
      await click("Stop runtime");
      expect(actions.at(-1)).toMatchObject({
        viewId: "stop-2",
        action: { kind: "stop_machine", confirmation: "inventory/2" },
      });
      await send(stopIndex, {
        kind: "machine_control_finished",
        result: "stop_requested",
      });
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
        "Stop requested",
      );
      await click("Close");

      await click("Change mode");
      expect(managementAttempts.at(-1)).toMatchObject({
        savedMachine: machine.id,
        machineIntent: "mode",
      });
      const modeIndex = attempts.length - 1;
      await send(modeIndex, {
        kind: "manage_machine",
        viewId: "mode-1",
        intent: "mode",
        report: running,
        inventoryChanged: false,
      });
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(
        "removes its automatic startup",
      );
      await click("Switch to On demand");
      expect(actions.at(-1)).toMatchObject({
        viewId: "mode-1",
        action: {
          kind: "set_machine_mode",
          mode: "on_demand",
          confirmation: "inventory/1",
        },
      });
      await send(modeIndex, {
        kind: "machine_control_finished",
        result: "mode_changed",
      });
      await click("Close");

      const beforeUpdateInspection = attempts.length;
      await click("Inspect update");
      expect(
        (document.getElementById("ssh-address") as HTMLInputElement).value,
      ).toBe("fixture");
      expect(attempts).toHaveLength(beforeUpdateInspection);
      await click("Cancel");

      await click("Change address");
      const addressInput = document.getElementById(
        "ssh-address",
      ) as HTMLInputElement;
      expect(addressInput.value).toBe("fixture");
      expect(addressInput.readOnly).toBe(false);
      await fill("ssh-address", "other-alias");
      await submit();
      expect(managementAttempts.at(-1)).toMatchObject({
        savedMachine: machine.id,
        changeAddress: true,
        address: "other-alias",
      });
      const editIndex = attempts.length - 1;
      await send(editIndex, {
        kind: "failed",
        code: "SSH_MACHINE_CHANGED",
        message: "Different machine",
      });
      expect(
        document.querySelector('[role="dialog"] [role="alert"]')?.textContent,
      ).toContain("different machine");
      expect(saved[0]!.address).toBe("fixture");
      await click("Retry");
      saved[0]!.address = "other-alias";
      await send(attempts.length - 1, { kind: "recovered" });
      expect(document.querySelector('[role="dialog"]')).toBeNull();
      expect(document.body.textContent).toContain("other-alias");

      const hostActionsBeforeDisconnect = actions.length;
      await click("Disconnect");
      expect(clientOnlyActions).toEqual(["ssh_machine_disconnect"]);
      expect(actions.length).toBe(hostActionsBeforeDisconnect);
      expect(document.body.textContent).toContain("Disconnected");
      await click("Remove connection");
      expect(
        document.querySelector('[role="alertdialog"]')?.textContent,
      ).toContain("only from this Desktop");
      expect(saved).toHaveLength(1);
      await click("Remove connection");
      expect(clientOnlyActions).toEqual([
        "ssh_machine_disconnect",
        "ssh_machine_forget",
      ]);
      expect(actions.length).toBe(hostActionsBeforeDisconnect);
      expect(document.body.textContent).not.toContain("Host A");

      // Home submits once after the exact saved machine is authenticated.
      const { AddMachineDialog } = await import("./add-machine-dialog");
      const preset = {
        kind: "create" as const,
        name: "From Home",
        icon: "📁",
        description: null,
        path: "/same/project",
      };
      const homeIndex = attempts.length;
      await act(async () => {
        root.render(
          <AddMachineDialog
            open
            target={{ savedMachine: machine.id }}
            initialProvision={preset}
            onOpenChange={() => {}}
            onProjectReady={async () => true}
          />,
        );
        await tick();
      });
      expect(attempts.length).toBe(homeIndex + 1);
      const previousCount = actions.length;
      await send(homeIndex, {
        kind: "projects",
        machine,
        projects: [],
        viewId: "home-ready",
        notice: null,
        canProvision: true,
      });
      expect(actions).toHaveLength(previousCount + 1);
      expect(actions.at(-1)).toMatchObject({
        viewId: "home-ready",
        action: { kind: "provision_project", request: preset },
      });
      await send(homeIndex, { kind: "provision_connection_lost", machine });
      await click("Reconnect to check");
      await send(homeIndex + 1, {
        kind: "projects",
        machine,
        projects: [],
        viewId: "home-check",
        notice: null,
        canProvision: true,
        pending: [pendingProvision],
      });
      expect(actions).toHaveLength(previousCount + 1);
      await click("Check");
      expect(actions.at(-1)).toMatchObject({
        viewId: "home-check",
        action: { kind: "check_provision", key: pendingProvision.key },
      });
      // The same explicit Git dialog is used before a project exists on
      // the remote machine. A lost save reply only permits a receipt check.
      const authClone = {
        kind: "clone" as const,
        url: "https://fixture.invalid/clone.git",
        targetPath: "/host/new",
      };
      const authIndex = attempts.length;
      await act(async () => {
        root.render(
          <AddMachineDialog
            key="auth-clone"
            open
            target={{ savedMachine: machine.id }}
            initialProvision={authClone}
            onOpenChange={() => {}}
            onProjectReady={async () => true}
          />,
        );
        await tick();
      });
      await send(authIndex, {
        kind: "projects",
        machine,
        projects: [],
        viewId: "auth-ready",
        notice: null,
        canProvision: true,
      });
      expect(actions.at(-1)).toMatchObject({
        viewId: "auth-ready",
        action: { kind: "provision_project", request: authClone },
      });
      await send(authIndex, {
        kind: "provision_auth",
        viewId: "auth-plan",
        machine,
        request: authClone,
        notice: null,
        plan: {
          machineName: machine.name,
          remoteUrl: authClone.url,
          authMethod: "https",
          planId: "fixture-plan",
          storage: {
            kind: "file",
            storagePath: "/host/account/.git-credentials",
          },
        },
      });
      expect(document.body.textContent).toContain(
        "/host/account/.git-credentials",
      );
      await fill("git-remote-auth-username", "fixture-user");
      await fill("git-remote-auth-token", "synthetic-token");
      await submit();
      expect(actions.at(-1)).toMatchObject({
        viewId: "auth-plan",
        action: {
          kind: "save_provision_credentials",
          submission: { planId: "fixture-plan" },
        },
      });
      expect(document.querySelector('input[name="password"]')).toBeNull();
      await send(authIndex, {
        kind: "provision_auth_connection_lost",
        machine,
        request: authClone,
        planId: "fixture-plan",
      });
      await click("Reconnect to check");
      await send(authIndex + 1, {
        kind: "projects",
        machine,
        projects: [],
        viewId: "auth-check",
        notice: null,
        canProvision: true,
      });
      expect(document.querySelector('input[name="password"]')).toBeNull();
      expect(document.body.textContent).toContain("The save result is unknown");
      await click("Check save result");
      expect(actions.at(-1)).toMatchObject({
        viewId: "auth-check",
        action: {
          kind: "check_provision_credentials",
          request: authClone,
          planId: "fixture-plan",
        },
      });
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
