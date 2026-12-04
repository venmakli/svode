import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { mockNativeIpc, clearNativeMocks } from "@/platform/native/testing";
import { inspectAppManifest, revokeAppSource } from "./apps-api";

test("a remote static App gets a presentation source; other types and prior peers stay metadata-only", async () => {
  const dom = new JSDOM("", { url: "http://localhost" });
  const previous = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", {
    value: dom.window,
    configurable: true,
  });
  const calls: { operation: string; args: unknown }[] = [];
  let type: "static" | "url" | "process" = "static";
  let supported = true;
  mockNativeIpc((operation, args) => {
    calls.push({ operation, args });
    if (operation === "app_manifest_metadata")
      return { status: "metadata", runtimeType: type, ownerDirectory: "dash" };
    if (operation === "open_web_viewport") {
      if (!supported)
        throw { class: "remote_capability_unavailable", update_host: true };
      return {
        viewportUrl: "http://127.0.0.1:47001/nested/index.html",
        capabilityToken: "issued",
      };
    }
    if (operation === "revoke_web_viewport") return null;
    throw new Error("unexpected fallback");
  });
  try {
    const projectPath = 'svode-remote:["host","copy"]';
    const owner = {
      projectPath,
      spacePath: projectPath,
      spaceId: null,
      ownerPath: "dash",
    };
    const session = await inspectAppManifest(owner);
    expect(session).toMatchObject({
      status: "ready",
      runtimeType: "static",
      viewportUrl: "http://127.0.0.1:47001/nested/index.html",
      capabilityToken: "issued",
    });
    expect(calls[1]).toEqual({
      operation: "open_web_viewport",
      args: {
        source: {
          kind: "project",
          profile: "static_app",
          projectPath,
          spaceId: null,
          targetPath: "dash",
        },
        theme: "light",
      },
    });
    await revokeAppSource("issued");
    supported = false;
    expect(await inspectAppManifest(owner)).toMatchObject({
      status: "metadata",
      runtimeType: "static",
      refreshError:
        "Unavailable in a remote project. Update Svode on the host.",
    });
    supported = true;
    for (const next of ["url", "process"] as const) {
      type = next;
      expect(await inspectAppManifest(owner)).toMatchObject({
        status: "metadata",
        runtimeType: next,
      });
    }
    expect(calls.map((c) => c.operation)).toEqual([
      "app_manifest_metadata",
      "open_web_viewport",
      "revoke_web_viewport",
      "app_manifest_metadata",
      "open_web_viewport",
      "app_manifest_metadata",
      "app_manifest_metadata",
    ]);
  } finally {
    clearNativeMocks();
    if (previous) Object.defineProperty(globalThis, "window", previous);
    else Reflect.deleteProperty(globalThis, "window");
    dom.window.close();
  }
});
