import { expect, test } from "bun:test";
import { act } from "react";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import { setLocale } from "@/paraglide/runtime";
import * as m from "@/paraglide/messages.js";
import { localHomeError } from "@/platform/runtime/local-home-error";

for (const locale of ["en", "ru"] as const) {
  test(`local bootstrap failures keep the reason and the recovery action in ${locale}`, async () => {
    const dom = await createTestDom();
    const { LocalRuntimeStartup } = await import("./local-runtime-startup");
    setLocale(locale, { reload: false });
    let retries = 0;
    async function retry() {
      retries++;
    }
    mockNativeIpc((command) => {
      expect(command).toBe("local_machine_update");
      return {
        outcome: "waiting",
        work: [
          {
            id: 1,
            kind: "operation",
            operation: "sync",
            address: { scope: "host" },
          },
        ],
        updateConfirmation: "candidate:1",
      };
    });
    try {
      const render = async (code: string) => {
        const failure = localHomeError({
          class: "operation",
          code: "LOCAL_HOME_CONNECTION_UNAVAILABLE",
          evidence: {
            failure: {
              class: "operation",
              code,
              evidence: { message: "test diagnostic" },
            },
          },
        })!;
        await dom.render(
          <LocalRuntimeStartup
            key={code}
            failure={failure}
            checking={false}
            retry={retry}
          />,
        );
      };
      const find = (label: string) =>
        Array.from(dom.document.querySelectorAll("button")).find(
          (b) => b.textContent === label,
        );
      for (const [code, heading, canRetry] of [
        ["LEGACY_MIGRATION_REQUIRED", m.local_runtime_migration(), false],
        ["FIRST_OPEN_INCOMPLETE", m.local_runtime_incomplete(), true],
        ["INSTALL_DOWNGRADE", m.local_runtime_downgrade(), false],
        ["INSTALL_SOURCE_UNVERIFIED", m.local_runtime_unverified(), true],
        ["RECOVERY_FAILED", m.local_runtime_recovery(), true],
        ["UPDATE_WAITING_INCOMPATIBLE", m.local_runtime_waiting(), true],
      ] as const) {
        await render(code);
        expect(dom.document.querySelector("h1")?.textContent).toBe(heading);
        expect(Boolean(find(m.app_retry()))).toBe(canRetry);
        expect(dom.document.body.textContent).not.toContain("test diagnostic");
        await act(async () => find(m.local_runtime_details())!.click());
        expect(dom.document.body.textContent).toContain("test diagnostic");
      }
      expect(dom.document.body.textContent).toContain("sync");
      expect(find(m.settings_machines_update_now())).toBeDefined();
      await render("UPDATING_RESTARTING");
      expect(dom.document.body.textContent).toContain(
        m.local_runtime_restarting(),
      );
      expect(find(m.app_retry())).toBeUndefined();
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 1100));
      });
      expect(retries).toBe(1);
    } finally {
      clearNativeMocks();
      await dom.dispose();
      setLocale("en", { reload: false });
    }
  });
}
