import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { GalleryCover } from "./gallery-cover";

test("Gallery mounts canonical and old Space-relative cover sources through the same capability", async () => {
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
      writable: true,
      value,
    });
  }
  const projectPath = 'svode-remote:["fixture-machine","fixture-project"]';
  setActiveCopySession(21);
  const issues: Record<string, unknown>[] = [];
  const revoked: unknown[] = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request } = args as {
        request: {
          type: string;
          operation?: string;
          params?: Record<string, unknown>;
        };
      };
      if (request.type === "connect_signals") return 1;
      if (request.type === "set_signal_interest") return null;
      if (request.operation === "content_source_issue") {
        issues.push(request.params!);
        return {
          capabilityToken: `cover-${issues.length}`,
          sourceSpacePath: projectPath,
          sourcePath: request.params!.targetPath,
        };
      }
      if (request.operation === "content_source_revoke") {
        revoked.push(request.params?.capabilityToken);
        return null;
      }
      throw new Error(String(request.operation));
    },
    { rawRuntimeRequests: true },
  );
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, scheme: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, scheme) =>
    `${scheme}://localhost/${path}`;
  const root = createRoot(document.getElementById("app")!);
  try {
    for (const [index, path] of [
      ".assets/old.png",
      "Tasks/Item/cover.png",
      "Archive/Tasks/Item/cover.png",
    ].entries()) {
      await act(async () => {
        root.render(
          <GalleryCover
            cover={{ kind: "image", src: path, position: 70 }}
            coverFit="cover"
            coverAspect="16/9"
            projectPath={projectPath}
            spacePath={projectPath}
          />,
        );
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
      expect(issues.at(-1)).toMatchObject({
        projectPath,
        spaceId: null,
        targetPath: path,
        kind: "asset",
      });
      expect(issues.at(-1)).not.toHaveProperty("documentPath");
      expect(document.querySelector("img")?.getAttribute("src")).toBe(
        `svode-content://localhost/cover-${index + 1}`,
      );
    }
    await act(async () => root.unmount());
    expect(revoked).toEqual(["cover-1", "cover-2", "cover-3"]);
  } finally {
    clearNativeMocks();
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    dom.window.close();
  }
});
