import { expect, test } from "bun:test";
import { toast } from "sonner";
import { mockNativeIpc, clearNativeMocks } from "@/platform/native/testing";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { createTemplate } from "./templates-api";
import { RuntimeCreationUnconfirmed } from "@/features/runtime-connection/recovery";
import { createTestDom } from "@/shared/testing/dom";

test("an unknown template creation reads the original key, does not create again, and checks only its copy", async () => {
  const dom = await createTestDom();
  const projectPath = 'svode-remote:["machine","project"]';
  const key = { instanceId: "instance", key: "operation" };
  const calls: Array<Record<string, unknown>> = [];
  let known = false;
  setActiveCopySession(8);
  mockNativeIpc(
    (_command, args) => {
      const { request, copySession } = args as {
        request: Record<string, unknown>;
        copySession: number;
      };
      calls.push({ ...request, copySession });
      if (request.type === "call")
        throw { class: "creation_outcome_unknown", key };
      if (!known) throw { class: "operation_outcome_unknown" };
      return { status: "completed", value: "Tasks/.templates/Preset.md" };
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
  const checked = Promise.withResolvers<void>();
  toast.loading = (() => "notice") as never;
  toast.dismiss = (() => "notice") as never;
  toast.warning = ((_message, options) => {
    const action = options?.action;
    if (action && typeof action === "object" && "onClick" in action) {
      check = () =>
        action.onClick(
          new dom.document.defaultView!.MouseEvent(
            "click",
          ) as unknown as Parameters<typeof action.onClick>[0],
        );
    }
    return "notice";
  }) as typeof toast.warning;
  toast.success = (() => {
    checked.resolve();
    return "notice";
  }) as never;
  try {
    await expect(
      createTemplate({
        spacePath: projectPath,
        projectPath,
        collectionPath: "Tasks",
        title: "Preset",
        kind: "leaf",
      }),
    ).rejects.toBeInstanceOf(RuntimeCreationUnconfirmed);
    expect(check).toBeDefined();
    known = true;
    check?.();
    await checked.promise;
    expect(calls.map((call) => call.type)).toEqual([
      "call",
      "check_outcome",
      "check_outcome",
    ]);
    for (const call of calls.slice(1))
      expect(call).toMatchObject({
        operation: "create_template",
        params: { space: projectPath, projectPath },
        key,
        copySession: 8,
      });
  } finally {
    Object.assign(toast, saved);
    clearNativeMocks();
    setActiveCopySession(undefined);
    await dom.dispose();
  }
});
