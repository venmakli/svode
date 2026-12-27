import { expect, test } from "bun:test";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { createPage } from "../api/page-api";
import { PageCreationUnconfirmed } from "./creation-outcome";

test("creation Check reads the same key, and immediate recovery returns the original Page", async () => {
  const dom = await createTestDom();
  const key = { instanceId: "instance", key: "request" };
  const projectPath = 'svode-remote:["host","project"]';
  const calls: Array<Record<string, unknown>> = [];
  setActiveCopySession(5);
  const created = { path: "Notes.md", body: "", meta: { title: "Notes" } };
  let outcome: Promise<unknown> = Promise.resolve(created);
  mockNativeIpc(
    (_command, args) => {
      const { request, copySession } = args as {
        request: Record<string, unknown>;
        copySession?: number;
      };
      calls.push({ ...request, copySession });
      if (request.type === "call")
        throw { class: "creation_outcome_unknown", key };
      return outcome.then((value) => ({ status: "completed", value }));
    },
    { rawRuntimeRequests: true },
  );
  const saved = {
    loading: toast.loading,
    dismiss: toast.dismiss,
    warning: toast.warning,
    success: toast.success,
  };
  let check: (() => void) | undefined;
  const messages: unknown[] = [];
  const confirmed = Promise.withResolvers<void>();
  toast.loading = ((message: unknown) => {
    messages.push(message);
    return "notification";
  }) as never;
  let dismissed = Promise.withResolvers<void>();
  toast.dismiss = (() => {
    dismissed.resolve();
    return "notification";
  }) as never;
  toast.warning = ((message, options) => {
    messages.push(message);
    const action = options?.action;
    if (action && typeof action === "object" && "onClick" in action) {
      check = () => {
        const event = new dom.document.defaultView!.MouseEvent("click");
        action.onClick(
          event as unknown as Parameters<typeof action.onClick>[0],
        );
      };
    }
    return "notification";
  }) as typeof toast.warning;
  toast.success = ((message: unknown) => {
    messages.push(message);
    confirmed.resolve();
    return "notification";
  }) as never;

  const create = () =>
    createPage({
      title: "Notes",
      spacePath: projectPath,
      parentPath: null,
      projectPath,
    });

  try {
    expect((await create()).path).toBe("Notes.md");
    expect(calls.map(({ type }) => type)).toEqual(["call", "check_outcome"]);
    expect(calls[1]).toMatchObject({
      operation: "create_page",
      params: { space: projectPath, projectPath },
      key,
    });

    // Another user action is initially unreadable, then explicitly checked.
    outcome = Promise.reject({ class: "operation_outcome_unknown" });
    void outcome.catch(() => undefined);
    await expect(create()).rejects.toBeInstanceOf(PageCreationUnconfirmed);
    expect(messages.at(-1)).toBe(m.runtime_error_outcome_unknown());
    expect(check).toBeDefined();
    outcome = Promise.resolve(created);
    check?.();
    await confirmed.promise;
    expect(messages.at(-1)).toBe(m.toast_page_created());
    expect(calls.map(({ type }) => type)).toEqual([
      "call",
      "check_outcome",
      "call",
      "check_outcome",
      "check_outcome",
    ]);
    expect(calls[4]).toMatchObject({
      params: { space: projectPath, projectPath },
      key,
      copySession: 5,
    });

    outcome = Promise.reject({ class: "operation_outcome_unknown" });
    void outcome.catch(() => undefined);
    await expect(create()).rejects.toBeInstanceOf(PageCreationUnconfirmed);
    const beforeSwitch = calls.length;
    const successes = messages.filter(
      (message) => message === m.toast_page_created(),
    ).length;
    setActiveCopySession(6);
    dismissed = Promise.withResolvers<void>();
    check?.();
    await dismissed.promise;
    expect(calls.length).toBe(beforeSwitch);
    expect(
      messages.filter((message) => message === m.toast_page_created()).length,
    ).toBe(successes);
  } finally {
    clearNativeMocks();
    Object.assign(toast, saved);
    await dom.dispose();
  }
});
