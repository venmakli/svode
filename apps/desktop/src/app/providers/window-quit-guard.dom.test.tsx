import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, mock, test } from "bun:test";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";
import type { WindowQuitTicket } from "@/platform/native/window";

if (process.env.SVODE_WINDOW_QUIT_GUARD_DOM !== "1") {
  test("renderer native Quit hold, existing decisions and stale replies", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_WINDOW_QUIT_GUARD_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  }, 30_000);
} else {
  test("ready window remains sealed, native cancel releases it, existing decision remains interactive", async () => {
    const dom = await createTestDom();
    const model = await import("@/features/artifact");
    mock.module("@/features/space", () => ({
      hasPendingRootEntry: () => false,
    }));
    let begin!: (ticket: WindowQuitTicket) => void;
    let end!: (ticket: WindowQuitTicket) => void;
    let registration = "";
    let nativeActive = 0;
    const replies: Array<[number, boolean]> = [];
    mock.module("@/platform/native/window", () => ({
      registerWindowQuitGuard: async (
        id: string,
        ask: typeof begin,
        cancel: typeof end,
      ) => {
        registration = id;
        begin = ask;
        end = cancel;
        return async () => {
          nativeActive = 0;
        };
      },
      completeWindowQuitGuard: async (
        ticket: WindowQuitTicket,
        ready: boolean,
      ) => {
        replies.push([ticket.attempt, ready]);
      },
      windowQuitGuardStatus: async (ticket: WindowQuitTicket) =>
        ticket.attempt === nativeActive,
    }));
    const { useWindowQuitGuard } = await import("./window-quit-guard");
    let edits = 0;
    let choices = 0;
    function Window() {
      useWindowQuitGuard();
      return (
        <>
          <button data-edit onClick={() => edits++}>
            Edit
          </button>
          <div data-page-discard-confirmation="leave">
            <button data-choice onClick={() => choices++}>
              Stay
            </button>
          </div>
        </>
      );
    }
    const tick = () =>
      act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    let save = Promise.withResolvers<"ready" | "blocked">();
    let saves = 0;
    const guard = model.registerActiveContentDeactivation(() => {
      saves++;
      return save.promise;
    });
    try {
      await dom.render(<Window />);
      const one = { attempt: 1, registration };
      nativeActive = 1;
      begin(one);
      begin(one);
      await tick();
      expect(saves).toBe(1);
      expect(model.isContentQuitHeld()).toBe(true);
      dom.document.querySelector<HTMLElement>("[data-edit]")!.click();
      dom.document.querySelector<HTMLElement>("[data-choice]")!.click();
      expect(edits).toBe(0);
      expect(choices).toBe(1);
      save.resolve("ready");
      await tick();
      expect(replies).toEqual([[1, true]]);
      // Reply alone does not thaw while another native window is prepared.
      expect(() => model.requireContentDraftEditable()).toThrow();
      dom.document.querySelector<HTMLElement>("[data-edit]")!.click();
      expect(edits).toBe(0);
      nativeActive = 0;
      end(one);
      await tick();
      expect(model.isContentQuitHeld()).toBe(false);
      dom.document.querySelector<HTMLElement>("[data-edit]")!.click();
      expect(edits).toBe(1);

      // Old Begin/End and acknowledgements cannot affect the next hold.
      begin(one);
      await tick();
      expect(saves).toBe(1);
      save = Promise.withResolvers();
      const two = { attempt: 2, registration };
      nativeActive = 2;
      begin(two);
      await tick();
      end(one);
      expect(model.isContentQuitHeld()).toBe(true);
      nativeActive = 0;
      end(two);
      save.resolve("ready");
      await tick();
      expect(replies).toEqual([[1, true]]);
      expect(model.isContentQuitHeld()).toBe(false);

      const edit = dom.document.querySelector<HTMLElement>("[data-edit]")!;
      edit.dispatchEvent(new Event("compositionstart", { bubbles: true }));
      nativeActive = 3;
      begin({ attempt: 3, registration });
      await tick();
      // The OS still owns unfinished composing text: do not approve or
      // disturb the input before it has become an ordinary owner draft.
      expect(replies).toEqual([
        [1, true],
        [3, false],
      ]);
      expect(model.isContentQuitHeld()).toBe(false);
      edit.dispatchEvent(new Event("compositionend", { bubbles: true }));
      nativeActive = 0;
    } finally {
      guard();
      await dom.dispose();
    }
  });
}
