import { expect, test } from "bun:test";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { useAssetSourceUrl } from "./use-asset-source";

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

test("an embedded image holds its exact cross-Space source and revokes on change and detach", async () => {
  const dom = new JSDOM("<div id=app></div>", { url: "http://localhost/" });
  const previous = new Map<string, PropertyDescriptor | undefined>();
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
  const issued: string[] = [];
  const revoked: string[] = [];
  const validations: string[] = [];
  const interests: unknown[] = [];
  let publish: ((signal: unknown) => void) | undefined;
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel } = args as {
        request: {
          type: string;
          scope?: unknown;
          operation?: string;
          params?: Record<string, unknown>;
        };
        channel?: { onmessage: (message: unknown) => void };
      };
      if (request.type === "connect_signals") {
        publish = channel?.onmessage;
        return 1;
      }
      if (request.type === "set_signal_interest") {
        interests.push(request.scope);
        return null;
      }
      if (request.operation === "content_source_issue") {
        const token = `token-${issued.length + 1}`;
        issued.push(token);
        expect(request.params).toMatchObject({
          projectPath: "/project",
          spaceId: "notes",
          targetPath: "../.assets/image.png",
          kind: "asset",
          documentPath: "Page.md",
        });
        return {
          capabilityToken: token,
          sourceSpacePath: "/project",
          sourcePath: ".assets/image.png",
        };
      }
      if (request.operation === "content_source_validate") {
        validations.push(String(request.params?.capabilityToken));
        throw {
          kind: "operation",
          code: "content_source",
          evidence: { kind: "source_changed", message: "changed" },
        };
      }
      if (request.operation === "content_source_revoke") {
        revoked.push(String(request.params?.capabilityToken));
        return null;
      }
      throw new Error(String(request.operation));
    },
    { rawRuntimeRequests: true },
  );
  (
    window as unknown as {
      __TAURI_INTERNALS__: { convertFileSrc: (p: string, s: string) => string };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, scheme) =>
    `${scheme}://localhost/${path}`;
  const root = createRoot(document.getElementById("app")!);
  function Surface() {
    const url = useAssetSourceUrl({
      projectPath: "/project",
      spacePath: "/project/notes",
      spaceId: "notes",
      assetPath: "../.assets/image.png",
      documentPath: "Page.md",
    });
    return <img src={url} alt="preview" />;
  }
  try {
    await act(async () => {
      root.render(<Surface />);
      await settle();
    });
    await act(settle);
    expect(document.querySelector("img")?.getAttribute("src")).toBe(
      "svode-content://localhost/token-1",
    );
    expect(interests).toContainEqual({
      kind: "space",
      project: "/project",
      space: "/project",
    });
    await act(async () => {
      publish?.({
        name: "attachments:invalidated",
        payload: {
          projectPath: "/other",
          spacePath: "/other",
          changes: [{ path: ".assets/image.png", kind: "binary" }],
        },
      });
      await settle();
    });
    expect(validations).toEqual([]);
    await act(async () => {
      publish?.({
        name: "attachments:invalidated",
        payload: {
          projectPath: "/project",
          spacePath: "/project",
          changes: [{ path: ".assets/image.png", kind: "binary" }],
        },
      });
      await settle();
    });
    await act(settle);
    expect(validations).toEqual(["token-1"]);
    expect(revoked).toEqual(["token-1"]);
    expect(document.querySelector("img")?.getAttribute("src")).toBe(
      "svode-content://localhost/token-2",
    );
    await act(async () => {
      root.unmount();
      await settle();
    });
    expect(revoked).toEqual(["token-1", "token-2"]);
  } finally {
    clearNativeMocks();
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    dom.window.close();
  }
});
