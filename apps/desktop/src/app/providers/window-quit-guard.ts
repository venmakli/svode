import { useEffect } from "react";
import {
  beginContentQuitHold,
  isActiveContentAwaitingDecision,
} from "@/features/artifact";
import { hasPendingRootEntry } from "@/features/space";
import {
  completeWindowQuitGuard,
  registerWindowQuitGuard,
  windowQuitGuardStatus,
  type WindowQuitTicket,
} from "@/platform/native/window";

/** Quit uses the existing draft guard; no second dialog or change to the
 * ordinary navigation/Close policy. The native coordinator owns the attempt
 * and only cancellation can thaw an acknowledged renderer. */
export function useWindowQuitGuard() {
  useEffect(() => {
    const registration = crypto.randomUUID();
    let disposed = false;
    let unlisten: (() => Promise<void>) | undefined;
    let pending = false;
    let active: {
      ticket: WindowQuitTicket;
      release: () => void;
    } | null = null;

    let composition: EventTarget | null = null;
    const compositionStarted = (event: Event) => {
      if (!active) composition = event.target;
    };
    const compositionEnded = () => {
      composition = null;
    };
    document.addEventListener("compositionstart", compositionStarted, true);
    document.addEventListener("compositionend", compositionEnded, true);

    const current = (ticket: WindowQuitTicket) =>
      active?.ticket.attempt === ticket.attempt &&
      active.ticket.registration === ticket.registration;
    const end = (ticket: WindowQuitTicket) => {
      if (!current(ticket)) return;
      const held = active;
      active = null;
      held?.release();
    };
    const acknowledge = (ticket: WindowQuitTicket, ready: boolean) =>
      completeWindowQuitGuard(ticket, ready).catch((error) =>
        console.warn("Could not acknowledge native Quit guard:", error),
      );

    const begin = async (ticket: WindowQuitTicket) => {
      if (disposed || ticket.registration !== registration || active || pending)
        return;
      pending = true;
      try {
        if (!(await readStatus(ticket, false)) || disposed) return;
      } catch (error) {
        console.warn("Could not admit native Quit guard:", error);
        await acknowledge(ticket, false);
        return;
      } finally {
        pending = false;
      }
      // IME text may still exist only in the platform input session. Do
      // not blur/seal it prematurely; let the user finish and retry Quit.
      if (composition instanceof Node && composition.isConnected) {
        await acknowledge(ticket, false);
        return;
      }
      // Commit a focused title/property field through its ordinary blur
      // callback before sealing the draft entrypoints. The actual body and
      // metadata owners still flush and save using their normal access state.
      const focused = document.activeElement;
      if (
        focused instanceof HTMLElement &&
        focused.matches('input, textarea, [contenteditable="true"]')
      ) {
        focused.blur();
      }

      if (hasPendingRootEntry()) {
        await acknowledge(ticket, false);
        return;
      }
      const hold = beginContentQuitHold(() => {
        void acknowledge(ticket, false);
      });
      if (!hold) {
        await acknowledge(ticket, false);
        return;
      }
      const releaseInput = sealWindowInput();
      let checking = false;
      const heartbeat = async () => {
        if (checking || disposed || !current(ticket)) return;
        checking = true;
        try {
          const present = await readStatus(
            ticket,
            isActiveContentAwaitingDecision(),
          );
          if (!present) end(ticket);
        } catch (error) {
          // An unknown response cannot thaw a ready renderer: the owner
          // may still be checking the all-window barrier. Retry until the
          // coordinator confirms cancellation or this renderer is gone.
          console.warn("Could not read native Quit guard status:", error);
        } finally {
          checking = false;
        }
      };
      const interval = window.setInterval(() => void heartbeat(), 1000);
      active = {
        ticket,
        release: () => {
          window.clearInterval(interval);
          releaseInput();
          hold.release();
        },
      };
      // Recover from an old Begin delivered after a Cancel before starting
      // any save or user decision. The hold is already synchronous.
      try {
        if (!(await readStatus(ticket, false))) {
          end(ticket);
          return;
        }
      } catch (error) {
        console.warn("Could not admit native Quit guard:", error);
        await acknowledge(ticket, false);
        return; // heartbeat will confirm thaw
      }
      if (!current(ticket) || disposed) return;
      let ready = false;
      try {
        ready = (await hold.prepare()) === "ready" && !hasPendingRootEntry();
      } catch (error) {
        console.warn("Native Quit draft guard failed:", error);
      }
      if (current(ticket) && !disposed) await acknowledge(ticket, ready);
      // The coordinator can still be waiting for another window. Keep
      // input/draft owners sealed even after this successful acknowledgement.
    };

    void registerWindowQuitGuard(
      registration,
      (ticket) => void begin(ticket),
      end,
    )
      .then((cleanup) => {
        if (disposed)
          void retireRegistration(cleanup, () => {
            if (active) end(active.ticket);
          });
        else unlisten = cleanup;
      })
      .catch((error) => console.warn("Native Quit guard unavailable:", error));

    return () => {
      disposed = true;
      document.removeEventListener(
        "compositionstart",
        compositionStarted,
        true,
      );
      document.removeEventListener("compositionend", compositionEnded, true);
      // Unregister exact generation before releasing local effects. Native
      // page-load invalidation additionally covers a renderer that cannot
      // execute its disposal callback.
      const held = active;
      if (unlisten)
        void retireRegistration(unlisten, () => {
          if (held) end(held.ticket);
        });
    };
  }, []);
}

// All regular gestures/keyboard paths stop during the hold, including
// toolbars, sidebar navigation and old open input popovers. The existing
// Page/README save-block Stay/Discard dialog stays keyboard/mouse accessible.
// The actual body/metadata mutation owners also enforce the draft seal;
// this UI fence alone is not the authority to acknowledge ready.
function sealWindowInput() {
  const events = [
    "pointerdown",
    "pointerup",
    "mousedown",
    "mouseup",
    "click",
    "auxclick",
    "keydown",
    "keyup",
    "beforeinput",
    "input",
    "paste",
    "cut",
    "drop",
    "dragstart",
    "compositionstart",
    "contextmenu",
  ] as const;
  const block = (event: Event) => {
    const target = event.target;
    if (
      target instanceof Element &&
      target.closest("[data-page-discard-confirmation]") !== null
    )
      return;
    if (event.cancelable) event.preventDefault();
    event.stopImmediatePropagation();
  };
  for (const event of events) document.addEventListener(event, block, true);
  return () => {
    for (const event of events)
      document.removeEventListener(event, block, true);
  };
}

async function readStatus(ticket: WindowQuitTicket, waiting: boolean) {
  let timeout: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      windowQuitGuardStatus(ticket, waiting),
      new Promise<never>((_, reject) => {
        timeout = setTimeout(
          () => reject(new Error("Native Quit status deadline")),
          5000,
        );
      }),
    ]);
  } finally {
    clearTimeout(timeout);
  }
}

async function retireRegistration(
  unregister: () => Promise<void>,
  released: () => void,
) {
  // The coordinator also times the renderer out. While the old JS realm
  // remains alive, do not lose its cancellation/thaw to a transport error.
  for (;;) {
    try {
      await unregister();
      released();
      return;
    } catch (error) {
      console.warn("Native Quit registration disposal failed:", error);
      await new Promise((resolve) => setTimeout(resolve, 1000));
    }
  }
}
