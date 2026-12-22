import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";
import { typeIntoInput } from "@/shared/testing/dom-query";
import { ThemeProvider } from "@/components/ui/theme-provider";
import * as m from "@/paraglide/messages.js";
import { toast } from "sonner";

test("local Space errors, unconfirmed creation and failed opening are separate outcomes", async () => {
  // Radix selects its layout effect at import time. Load it after JSDOM,
  // even when an earlier test imported the UI for server rendering.
  if (process.env.SVODE_CREATE_SPACE_DOM !== "1") {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_CREATE_SPACE_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
    return;
  }
  const dom = await createTestDom();
  const { mockNativeIpc, clearNativeMocks } =
    await import("@/platform/native/testing");
  const { useSpaceStore } = await import("../model");
  const { CreateSpaceDialog } = await import("./create-space-dialog");
  const original = useSpaceStore.getState();
  const saved = {
    error: toast.error,
    warning: toast.warning,
    success: toast.success,
  };
  const notices: unknown[] = [];
  toast.error =
    toast.warning =
    toast.success =
      ((v: unknown) => notices.push(v)) as never;
  let count = 0,
    checks = 0;
  const closed: boolean[] = [];
  let failure: unknown;
  mockNativeIpc(
    (_, args) => {
      const { request: r } = args as {
        request: { operation: string; type: string };
      };
      if (r.operation === "project_path_exists") return false;
      if (r.type === "check_space_creation") {
        checks++;
        throw new Error("offline");
      }
      if (r.operation === "create_space") {
        count++;
        if (failure) throw failure;
        return {
          id: "docs",
          name: "Docs",
          status: "ready",
          path: "/project/docs",
        };
      }
      return null;
    },
    { rawRuntimeRequests: true },
  );
  useSpaceStore.setState({
    activeRootPath: "/project",
    spaces: [],
    openSpace: async () => {
      throw new Error("open failed");
    },
  });
  try {
    await dom.render(
      <ThemeProvider theme="light" setTheme={() => {}}>
        <CreateSpaceDialog open onOpenChange={(v) => closed.push(v)} />
      </ThemeProvider>,
    );
    const input = dom.document.querySelector<HTMLInputElement>("#space-name")!;
    const button = dom.document.querySelector<HTMLButtonElement>(
      'button[type="submit"]',
    )!;
    const edit = async (value: string) => {
      await typeIntoInput(input, value);
      await act(async () => {
        await new Promise((r) => setTimeout(r, 260));
      });
    };
    const submit = () =>
      act(async () => {
        button.focus();
        button.click();
        button.click();
      });
    const alert = () =>
      dom.document.querySelector('[role="alert"]')?.textContent;
    await edit("Docs");
    for (const [code, evidence, expected] of [
      [
        "file_already_exists",
        { kind: "file_already_exists", path: "/secret" },
        m.space_create_folder(),
      ],
      [
        "path_not_accessible",
        "Path not accessible: /secret",
        m.space_create_access(),
      ],
      [
        "general",
        "Protected project topology: secret marker",
        m.space_create_topology(),
      ],
      ["general", "unknown /secret", m.space_create_unknown()],
    ] as const) {
      failure = { class: "operation", code, evidence };
      await submit();
      expect(alert()).toBe(expected);
      expect(dom.document.activeElement === button).toBe(true);
      expect(input.value).toBe("Docs");
      expect(notices).toEqual([]);
      expect(closed).toEqual([]);
    }
    expect(count).toBe(4);
    await edit("Docs 2");
    expect(alert()).toBeUndefined();
    failure = { class: "creation_outcome_unknown", key: {} };
    await submit();
    expect(checks).toBe(1);
    expect(notices).toEqual([m.runtime_error_outcome_unknown()]);
    expect(closed).toEqual([false]);
    failure = null;
    await edit("Docs");
    await submit();
    expect(count).toBe(6);
    expect(notices).toEqual([
      m.runtime_error_outcome_unknown(),
      m.space_create_open(),
    ]);
    expect(closed).toEqual([false, false]);
    expect(useSpaceStore.getState().spaces[0]?.id).toBe("docs");
  } finally {
    Object.assign(toast, saved);
    clearNativeMocks();
    await dom.dispose();
    useSpaceStore.setState(original, true);
  }
}, 30000);
