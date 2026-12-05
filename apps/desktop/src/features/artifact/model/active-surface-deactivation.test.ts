import { expect, test } from "bun:test";
import {
  prepareActiveContentDeactivation,
  registerActiveContentDeactivation,
  registerSupplementalContentDeactivation,
} from "./active-surface-deactivation";

test("nested peek navigation prepares children and parents, shares a flight and retains blocked parents", async () => {
  const order: string[] = [];
  let allowParent = false;
  const main = registerActiveContentDeactivation(() => {
    order.push("main");
    return "ready";
  });
  const parent = registerSupplementalContentDeactivation(() => {
    order.push("parent");
    return allowParent ? "ready" : "blocked";
  });
  const child = registerSupplementalContentDeactivation(() => {
    order.push("child");
    return "ready";
  });
  try {
    const pending = prepareActiveContentDeactivation();
    expect(prepareActiveContentDeactivation()).toBe(pending);
    expect(await pending).toBe("blocked");
    expect(order).toEqual(["child", "parent"]);
    child();
    order.length = 0;
    allowParent = true;
    expect(await prepareActiveContentDeactivation()).toBe("ready");
    expect(order).toEqual(["parent", "main"]);
  } finally {
    child();
    parent();
    main();
  }
  expect(prepareActiveContentDeactivation()).toBeNull();
});

test("Quit seals new draft entry before running existing handlers and retains the hold until native cancellation", async () => {
  const {
    beginContentQuitHold,
    registerQuitDraftOwner,
    requireContentDraftEditable,
    isContentQuitHeld,
  } = await import("./active-surface-deactivation");
  const save = Promise.withResolvers<"ready">();
  let work = true;
  let prompts = 0;
  let invalidations = 0;
  let cancelled = 0;
  const owner = registerQuitDraftOwner(
    () => work,
    () => cancelled++,
  );
  const unregister = registerSupplementalContentDeactivation(async () => {
    prompts++;
    expect(isContentQuitHeld()).toBe(true);
    await save.promise;
    work = false;
    return "ready" as const;
  });
  const hold = beginContentQuitHold(() => invalidations++);
  try {
    expect(hold).not.toBeNull();
    expect(() => requireContentDraftEditable()).toThrow();
    const ready = hold!.prepare();
    expect(await prepareActiveContentDeactivation()).toBe("blocked");
    save.resolve("ready");
    expect(await ready).toBe("ready");
    expect(prompts).toBe(1);
    expect(invalidations).toBe(0);
    expect(() => requireContentDraftEditable()).toThrow();
    hold!.release();
    expect(cancelled).toBe(1);
    expect(() => requireContentDraftEditable()).not.toThrow();
  } finally {
    hold?.release();
    unregister();
    owner();
  }
});

test("Quit never approves an unregistered dirty owner, a changed owner, or an already-running navigation", async () => {
  const { beginContentQuitHold, registerQuitDraftOwner } =
    await import("./active-surface-deactivation");
  let invalidated = 0;
  let dirty = true;
  const owner = registerQuitDraftOwner(
    () => dirty,
    () => {},
  );
  let hold = beginContentQuitHold(() => invalidated++);
  try {
    expect(await hold!.prepare()).toBe("blocked");
    hold!.release();
    dirty = false;
    hold = beginContentQuitHold(() => invalidated++);
    const removeNew = registerQuitDraftOwner(
      () => false,
      () => {},
    );
    expect(invalidated).toBe(1);
    expect(await hold!.prepare()).toBe("blocked");
    hold!.release();
    removeNew();
    const pending = Promise.withResolvers<"ready">();
    const unregister = registerActiveContentDeactivation(() => pending.promise);
    try {
      const navigation = prepareActiveContentDeactivation();
      expect(beginContentQuitHold(() => {})).toBeNull();
      pending.resolve("ready");
      await navigation;
    } finally {
      unregister();
    }
  } finally {
    hold?.release();
    owner();
  }
});
