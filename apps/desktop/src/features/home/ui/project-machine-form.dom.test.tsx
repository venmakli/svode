import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";
import type {
  ProjectProvisionRequest,
  SshSavedMachine,
} from "@/features/project-provisioning";

if (process.env.SVODE_PROJECT_MACHINE_FORM_DOM !== "1") {
  test("machine selector and project forms", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PROJECT_MACHINE_FORM_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 20_000);
} else {
  test("local default, exact two-machine selection and host path inputs", async () => {
    const dom = await createTestDom();
    const { setLocale } = await import("@/paraglide/runtime.js");
    await setLocale("en", { reload: false });
    mock.module("@/components/ui/emoji-picker", () => ({
      EmojiPicker: () => <span />,
    }));
    const { CreateProjectDialog } = await import("./create-project-dialog");
    const { CloneProjectDialog } = await import("./clone-project-dialog");
    const { mockNativeIpc, clearNativeMocks } =
      await import("@/platform/native/testing");
    const events: unknown[] = [];
    mockNativeIpc((command, payload) => {
      events.push([command, payload]);
      return false;
    });
    const machines: SshSavedMachine[] = [
      { machine: { id: "a", name: "Alpha" }, address: "alpha" },
      { machine: { id: "b", name: "Beta" }, address: "beta" },
    ];
    const remote: { machine: string; request: ProjectProvisionRequest }[] = [];
    const route = (
      machine: SshSavedMachine,
      request: ProjectProvisionRequest,
    ) => remote.push({ machine: machine.machine.id, request });
    const local: unknown[] = [];
    const props = { open: true, onOpenChange: () => {}, onRemote: route };
    const tick = () => new Promise((resolve) => setTimeout(resolve, 20));
    const fill = async (id: string, value: string) => {
      const input = dom.document.getElementById(id) as HTMLInputElement;
      expect(input).toBeTruthy();
      await act(async () => {
        Object.getOwnPropertyDescriptor(
          dom.document.defaultView!.HTMLInputElement.prototype,
          "value",
        )!.set!.call(input, value);
        input.dispatchEvent(
          new dom.document.defaultView!.Event("input", { bubbles: true }),
        );
        input.dispatchEvent(
          new dom.document.defaultView!.Event("change", { bubbles: true }),
        );
        await tick();
      });
    };
    const select = async (name: string) => {
      const trigger = dom.document.querySelector(
        '[role="combobox"]',
      ) as HTMLElement;
      expect(trigger).toBeTruthy();
      await act(async () => {
        trigger.focus();
        trigger.dispatchEvent(
          new dom.document.defaultView!.KeyboardEvent("keydown", {
            key: "ArrowDown",
            bubbles: true,
          }),
        );
        await tick();
      });
      const option = Array.from(
        dom.document.querySelectorAll<HTMLElement>('[role="option"]'),
      ).find((o) => o.textContent?.includes(name));
      expect(option).toBeTruthy();
      await act(async () => {
        option!.click();
        await tick();
      });
    };
    const submit = async () => {
      await act(async () => {
        dom.document.querySelector("form")!.dispatchEvent(
          new dom.document.defaultView!.Event("submit", {
            bubbles: true,
            cancelable: true,
          }),
        );
        await tick();
      });
    };
    try {
      await dom.render(
        <CreateProjectDialog
          {...props}
          machines={[]}
          onSubmit={(...args) => {
            local.push(args);
          }}
        />,
      );
      expect(dom.document.getElementById("project-machine")).toBeNull();
      await dom.render(
        <CreateProjectDialog
          {...props}
          machines={machines}
          onSubmit={(...args) => {
            local.push(args);
          }}
        />,
      );
      expect(dom.document.getElementById("project-machine")?.textContent).toBe(
        "This computer",
      );
      expect(
        Array.from(dom.document.querySelectorAll("label"))[0]?.textContent,
      ).toBe("Where");
      expect(dom.document.getElementById("project-folder")).toBeTruthy();
      await fill("project-name", "Local project");
      await fill("project-folder", "/local/project");
      await submit();
      expect(local).toEqual([
        ["Local project", "📁", undefined, "/local/project"],
      ]);
      await select("Alpha");
      expect(dom.document.getElementById("project-folder")).toBeNull();
      expect(dom.document.getElementById("remote-project-folder")).toBeTruthy();
      await fill("remote-project-name", "Remote project");
      await fill("remote-project-folder", "/same/project");
      await submit();
      expect(remote[0]).toMatchObject({
        machine: "a",
        request: { kind: "create", path: "/same/project" },
      });
      await select("Beta");
      await fill("remote-project-name", "Remote project");
      await fill("remote-project-folder", "/same/project");
      await submit();
      expect(remote[1]).toMatchObject({
        machine: "b",
        request: { kind: "create", path: "/same/project" },
      });
      expect(local).toHaveLength(1);
      await dom.render(
        <CloneProjectDialog
          {...props}
          machines={machines}
          onSubmit={(...args) => {
            local.push(args);
          }}
        />,
      );
      await select("Beta");
      await fill("remote-project-url", "https://example.test/repo.git");
      await fill("remote-project-folder", "/same");
      await submit();
      expect(remote[2]).toEqual({
        machine: "b",
        request: {
          kind: "clone",
          url: "https://example.test/repo.git",
          targetPath: "/same/repo",
        },
      });
      expect(events).toEqual([]);
      expect(local).toHaveLength(1);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
