import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useState } from "react";
import type { SpaceInfo } from "@/features/space";

if (process.env.SVODE_REMOVAL_DIALOG_TEST !== "1") {
  test("remote project removal dialog", () => {
    const result = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_REMOVAL_DIALOG_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (result.status !== 0) throw new Error(result.stdout + result.stderr);
  });
} else {
  const key = 'svode-remote:["machine","project"]';
  const project: SpaceInfo = {
    id: key,
    path: key,
    name: "Plans",
    icon: "",
    description: "",
    machineName: "Review host",
    machineAddress: "review.example.test",
    hasSpaces: true,
    hasSchema: false,
    lastOpened: null,
    status: "ready",
    lfsState: "n/a",
  };

  mock.module("@/features/settings", () => ({
    AddMachineDialog: ({
      target,
      onProjectReady,
    }: {
      target: { savedCopy: string; registryOnly: boolean };
      onProjectReady: (key: string) => Promise<boolean>;
    }) => (
      <button onClick={() => void onProjectReady(target.savedCopy)}>
        {target.registryOnly ? "Authenticate registry" : "Open project"}
      </button>
    ),
  }));

  test("host busy refusal stays open; retry is explicit and unknown result only rechecks", async () => {
    const { createTestDom } = await import("@/shared/testing/dom");
    const dom = await createTestDom();
    const { RemoveProjectDialog } = await import("./remove-project-dialog");
    const { RuntimeOutcomeUnknownError } =
      await import("@/platform/runtime/client");
    const m = await import("@/paraglide/messages.js");
    const calls: Array<[boolean, boolean | undefined]> = [];
    async function remove(files: boolean, checkOnly?: boolean) {
      calls.push([files, checkOnly]);
      if (calls.length === 1) {
        throw {
          kind: "project_live_work",
          work: [
            {
              id: 2,
              kind: "agent_turn",
              agent: "Review Agent",
              cwd: "/host/notes",
            },
          ],
        };
      }
      if (calls.length === 2)
        throw new RuntimeOutcomeUnknownError("Outcome unknown");
    }
    function Harness() {
      const [open, setOpen] = useState(true);
      return (
        <RemoveProjectDialog
          open={open}
          onOpenChange={setOpen}
          onRemove={remove}
          remoteProject={project}
        />
      );
    }
    const click = async (label: string) => {
      const button = [...dom.document.querySelectorAll("button")].find(
        (item) => item.textContent === label,
      );
      expect(button).toBeTruthy();
      await act(async () => {
        button!.click();
      });
    };

    try {
      await dom.render(<Harness />);
      expect(dom.document.body.textContent).toContain("Review host");
      expect(dom.document.body.textContent).toContain("review.example.test");
      const checkbox =
        dom.document.querySelector<HTMLElement>('[role="checkbox"]');
      expect(checkbox?.getAttribute("aria-checked")).toBe("false");
      await act(async () => checkbox!.click());
      await click(m.project_delete_confirm());
      await click("Authenticate registry");
      expect(calls).toEqual([[true, false]]);
      expect(dom.document.body.textContent).toContain("Review Agent");
      expect(dom.document.body.textContent).toContain("/host/notes");
      await click(m.project_delete_retry());
      await click("Authenticate registry");
      expect(calls).toEqual([
        [true, false],
        [true, false],
      ]);
      expect(dom.document.body.textContent).toContain("Outcome unknown");
      await click(m.page_save_check_outcome());
      await click("Authenticate registry");
      expect(calls).toEqual([
        [true, false],
        [true, false],
        [true, true],
      ]);
      expect(dom.document.querySelector('[role="alertdialog"]')).toBeNull();
    } finally {
      await dom.dispose();
    }
  });
}
