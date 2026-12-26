import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useLayoutEffect } from "react";
import { createTestDom } from "@/shared/testing/dom";

if (!process.env.SVODE_HOME_OUTCOME_DOM) {
  test("Home readback on the local provisioning owner", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_HOME_OUTCOME_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 30_000);
} else {
  for (const operation of ["create_project", "project_clone"]) {
    test(
      operation + " retains a single check across UI and copy changes",
      async () => {
        const dom = await createTestDom();
        mock.module("@/components/ui/emoji-picker", () => ({
          EmojiPicker: () => null,
        }));
        const { mockNativeIpc, clearNativeMocks } =
          await import("@/platform/native/testing");
        const { setActiveCopySession } =
          await import("@/platform/runtime/copy-address");
        const { getSpaceSnapshot } = await import("@/features/space");
        const { useCreateRootProject } =
          await import("../hooks/use-create-root-project");
        const { useCloneRootProject } =
          await import("../hooks/use-clone-root-project");
        const { CreateProjectDialog } = await import("./create-project-dialog");
        const { CloneProjectDialog } = await import("./clone-project-dialog");
        const m = await import("@/paraglide/messages.js");
        const { toast } = await import("sonner");
        const creating = operation === "create_project";
        const key = { instanceId: "initial", key: operation };
        const path = "/work/" + operation;
        const project = { id: operation, name: "same", path, status: "ready" };
        const url = "https://example.test/" + operation + ".git";
        const opens: string[] = [];
        const checks: unknown[] = [];
        const calls: string[] = [];
        const gate = Promise.withResolvers<unknown>();
        const completed = { status: "completed", value: project };
        let outcome: unknown = { status: "running" };
        let refusal: unknown = { class: "creation_outcome_unknown", key };
        let readDenied = false;
        const openProject = async (id: string) => {
          opens.push(id);
          throw new Error("Open refused");
        };
        let submit!: (path: string) => Promise<void>;
        let auth = false;
        let cloneError: string | undefined;
        function Form() {
          const create = useCreateRootProject({
            openProject,
            setCreateDialogOpen: () => {},
          });
          const clone = useCloneRootProject({
            openProject,
            setCloneDialogOpen: () => {},
          });
          useLayoutEffect(() => {
            auth = clone.authOpen;
            cloneError = clone.cloningProject?.error;
            submit = async (target) => {
              if (creating) await create("same", "", undefined, target);
              else await clone.handleCloneProject(url, target);
            };
          });
          return creating ? (
            <CreateProjectDialog
              open
              onOpenChange={() => {}}
              onSubmit={create}
            />
          ) : (
            <CloneProjectDialog
              open
              onOpenChange={() => {}}
              onSubmit={clone.handleCloneProject}
            />
          );
        }
        mockNativeIpc(
          (_, args) => {
            const { request, copySession } = args as {
              request: { type: string; operation: string; key?: unknown };
              copySession?: number;
            };
            if (request.type === "check_project_creation") {
              checks.push({ ...request, copySession });
              if (readDenied)
                throw {
                  class: "operation",
                  code: "io",
                  evidence: { kind: "io" },
                };
              return outcome;
            }
            if (request.operation === "list_projects")
              return [{ ...project, id: "other", path: "/other" }, project];
            if (request.operation === "project_target_exists") return false;
            if (request.operation === "open_project_folder") return project;
            calls.push(request.operation);
            if (!refusal) return project;
            throw refusal;
          },
          { rawRuntimeRequests: true },
        );
        const fill = async (id: string, value: string) => {
          const input = dom.document.getElementById(id) as HTMLInputElement;
          await act(async () => {
            Object.getOwnPropertyDescriptor(
              dom.document.defaultView!.HTMLInputElement.prototype,
              "value",
            )!.set!.call(input, value);
            input.dispatchEvent(
              new dom.document.defaultView!.Event("input", { bubbles: true }),
            );
          });
        };
        const button = () =>
          dom.document.querySelector<HTMLButtonElement>(
            'button[type="submit"]',
          )!;
        try {
          setActiveCopySession(7);
          await dom.render(<Form />);
          await fill(
            creating ? "project-name" : "clone-url",
            creating ? "same" : url,
          );
          const folder = creating ? "project-folder" : "clone-target";
          await fill(folder, creating ? path : "/work");
          if (!creating)
            await act(async () => {
              await new Promise((resolve) => setTimeout(resolve, 240));
            });
          await act(async () => {
            button().focus();
            button().click();
          });
          expect(dom.document.activeElement).toBe(button());
          expect(button().textContent).toBe(m.page_save_check_outcome());
          expect(dom.document.body.textContent).toContain(
            m.home_provision_running_label(),
          );
          expect(
            (dom.document.getElementById(folder) as HTMLInputElement).value,
          ).toBe(creating ? path : "/work");
          expect(cloneError).toBeUndefined();
          toast.dismiss();
          readDenied = true;
          await act(async () => button().click());
          expect(dom.document.body.textContent).toContain(
            m.home_provision_unknown_label(),
          );
          setActiveCopySession(8);
          readDenied = false;
          outcome = gate.promise;
          await act(async () => {
            button().click();
            button().click();
          });
          expect(dom.document.body.textContent).toContain(
            m.home_provision_check_label(),
          );
          expect(checks).toEqual(
            Array(3).fill({
              type: "check_project_creation",
              operation,
              key,
              copySession: undefined,
            }),
          );
          expect(calls).toEqual([operation]);
          await act(async () => gate.resolve(completed));
          expect(opens).toEqual([]);
          expect(getSpaceSnapshot().rootSpaces.map((row) => row.id)).toEqual([
            "other",
            project.id,
          ]);
          expect(dom.document.activeElement).toBe(button());
          outcome = completed;
          await act(async () => submit(path));
          expect(opens).toEqual([project.id]);
          expect(cloneError).toBeUndefined();
          expect(
            getSpaceSnapshot().rootSpaces.filter(
              (row) => row.id === project.id,
            ),
          ).toHaveLength(1);
          outcome = {
            status: "failed",
            error: {
              class: "operation",
              code: creating ? "general" : "git_auth_required",
              evidence: creating
                ? "Project already exists"
                : { kind: "git_auth_required" },
            },
          };
          await act(async () => submit(path));
          if (creating) expect(opens).toEqual([project.id, project.id]);
          else {
            expect(auth).toBe(false);
            const lost = refusal;
            refusal = {
              class: "operation",
              code: "git_auth_required",
              evidence: { kind: "git_auth_required" },
            };
            await act(async () => submit(path));
            expect(auth).toBe(true);
            refusal = lost;
          }
          const late = Promise.withResolvers<unknown>();
          outcome = late.promise;
          let pending!: Promise<void>;
          await act(async () => {
            pending = submit(path);
          });
          dom.document.defaultView!.dispatchEvent(
            new dom.document.defaultView!.Event("blur"),
          );
          const count = opens.length;
          await act(async () => {
            late.resolve(completed);
            await pending;
          });
          expect(opens).toHaveLength(count);
          // A newer action can succeed while the old read is in flight.
          // Its completion must not navigate twice or replace the catalogue.
          const stale = Promise.withResolvers<unknown>();
          outcome = stale.promise;
          await act(async () => {
            pending = submit(path);
          });
          refusal = null;
          await act(async () => submit("/new-project"));
          expect(opens).toHaveLength(count + 1);
          await act(async () => {
            stale.resolve({
              status: "completed",
              value: { ...project, id: "obsolete" },
            });
            await pending;
          });
          expect(opens).toHaveLength(count + 1);
          expect(
            getSpaceSnapshot().rootSpaces.some((row) => row.id === "obsolete"),
          ).toBe(false);
          refusal = { class: "operation_outcome_unknown" };
          outcome = { status: "unknown" };
          await act(async () => submit(path));
          expect(checks.at(-1)).toMatchObject({ key: null, operation });
          expect(opens).toHaveLength(count + 1);
          expect(calls).toEqual(Array(creating ? 7 : 8).fill(operation));
        } finally {
          setActiveCopySession(undefined);
          clearNativeMocks();
          await dom.dispose();
        }
      },
    );
  }
}
