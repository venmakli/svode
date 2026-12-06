import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { isHostOwnedProject, setActiveHostOwnedProject } from "./copy-address";

test("same-machine ownership follows the explicit selected root, not arbitrary local paths", () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  try {
    expect(isHostOwnedProject("/selected-alias")).toBe(false);
    setActiveHostOwnedProject("/selected-alias");
    expect(isHostOwnedProject("/selected-alias")).toBe(true);
    expect(isHostOwnedProject("/physical-but-not-selected")).toBe(false);
    expect(isHostOwnedProject("svode-remote:opaque")).toBe(true);
    setActiveHostOwnedProject("/other");
    expect(isHostOwnedProject("/selected-alias")).toBe(false);
    expect(isHostOwnedProject("/other")).toBe(true);
    setActiveHostOwnedProject(undefined);
    expect(isHostOwnedProject("/other")).toBe(false);
  } finally {
    setActiveHostOwnedProject(undefined);
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
