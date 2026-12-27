import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { issueContentSource } from "./content-source-api";

test("source handles retain the original project and only use issued Space keys", async () => {
  const previous = Object.getOwnPropertyDescriptor(globalThis, "window");
  const dom = new JSDOM("", { url: "http://localhost" });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const address = { projectPath: "/first", spaceId: null, targetPath: "a.pdf" };
  let key: string | undefined;
  mockNativeIpc((operation) => {
    expect(operation).toBe("content_source_issue");
    return {
      capabilityToken: "file",
      sourceSpaceRelative: "other",
      sourceSpacePath: key,
    };
  });
  try {
    const pending = issueContentSource(address, "document");
    address.projectPath = "/second";
    const source = await pending;
    expect(source.contentProjectPath).toBe("/first");
    expect(source.sourceSpacePath).toBeUndefined();
    key = "opaque";
    const next = await issueContentSource(address, "document");
    expect(next.sourceSpacePath).toBe(key);
  } finally {
    clearNativeMocks();
    if (previous) Object.defineProperty(globalThis, "window", previous);
    else Reflect.deleteProperty(globalThis, "window");
    dom.window.close();
  }
});
