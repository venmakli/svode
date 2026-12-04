import { expect, test } from "bun:test";
import { act, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { useAssetSource } from "./use-asset-source";
import { mediaFailureDescription } from "../lib/failure-label";
import * as m from "@/paraglide/messages.js";
import { setActiveCopySession } from "@/platform/runtime/copy-address";

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

test.each([
  {
    project: "/project",
    space: "/project/notes",
    id: "notes",
    asset: "../.assets/image.png",
    ownerPath: ".assets/image.png",
    playback: false,
  },
  {
    project: 'svode-remote:["host","copy"]',
    space: 'svode-remote:["host","copy","notes"]',
    id: 'svode-remote:["host","copy","notes"]',
    asset: "../shared.wav",
    ownerPath: "shared.wav",
    playback: true,
  },
])(
  "embedded source is exact across Spaces, invalidation and detach: $asset",
  async ({ project, space, id, asset, ownerPath, playback }) => {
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
    if (playback) setActiveCopySession(7);
    const issued: string[] = [];
    const revoked: string[] = [];
    const validations: string[] = [];
    let playbackSupported = true;
    let decoderValidationOk = false;
    let reportPlayback:
      | ((code?: number, metadataLoaded?: boolean) => void)
      | undefined;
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
          if (!playbackSupported) throw { class: "invalid_parameters" };
          const token = `token-${issued.length + 1}`;
          issued.push(token);
          expect(request.params).toMatchObject({
            projectPath: project,
            spaceId: id,
            targetPath: asset,
            kind: playback ? "playback_asset" : "asset",
            documentPath: "Page.md",
          });
          return {
            capabilityToken: token,
            sourceSpacePath: project,
            sourcePath: ownerPath,
          };
        }
        if (request.operation === "content_source_validate") {
          validations.push(String(request.params?.capabilityToken));
          if (decoderValidationOk) return null;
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
        __TAURI_INTERNALS__: {
          convertFileSrc: (p: string, s: string) => string;
        };
      }
    ).__TAURI_INTERNALS__.convertFileSrc = (path, scheme) =>
      `${scheme}://localhost/${path}`;
    const root = createRoot(document.getElementById("app")!);
    function Surface() {
      const source = useAssetSource({
        projectPath: project,
        spacePath: space,
        spaceId: id,
        assetPath: asset,
        documentPath: "Page.md",
        allowPlayback: playback,
      });
      useEffect(() => {
        reportPlayback = source.onError;
      }, [source.onError]);
      return (
        <div data-source={source.url} data-failure={source.failure?.kind}>
          {source.failure ? (
            <p role="alert">{mediaFailureDescription(source.failure)}</p>
          ) : null}
        </div>
      );
    }
    try {
      await act(async () => {
        root.render(<Surface />);
        await settle();
      });
      await act(settle);
      expect(
        document.querySelector("[data-source]")?.getAttribute("data-source"),
      ).toBe("svode-content://localhost/token-1");
      expect(interests).toContainEqual({
        kind: "space",
        project,
        space: project,
      });
      await act(async () => {
        publish?.({
          name: "attachments:invalidated",
          payload: {
            projectPath: "/other",
            spacePath: "/other",
            changes: [{ path: ownerPath, kind: "binary" }],
          },
        });
        await settle();
      });
      expect(validations).toEqual([]);
      await act(async () => {
        publish?.({
          name: "attachments:invalidated",
          payload: {
            projectPath: project,
            spacePath: project,
            changes: [{ path: ownerPath, kind: "binary" }],
          },
        });
        await settle();
      });
      await act(settle);
      expect(validations).toEqual(["token-1"]);
      expect(revoked).toEqual(["token-1"]);
      expect(
        document.querySelector("[data-source]")?.getAttribute("data-source"),
      ).toBe("svode-content://localhost/token-2");
      if (playback) {
        const stalePlayer = reportPlayback;
        await act(async () => {
          publish?.({
            name: "runtime:refresh",
            payload: { projectPath: project, spaces: [space] },
          });
          await settle();
        });
        await act(settle);
        expect(revoked).toEqual(["token-1", "token-2"]);
        expect(
          document.querySelector("[data-source]")?.getAttribute("data-source"),
        ).toBe("svode-content://localhost/token-3");
        expect(validations).toEqual(["token-1"]);
        // A decoder callback from a retired player cannot check or
        // replace the new token; the current player can report a codec
        // refusal only after its exact source has been revalidated.
        decoderValidationOk = true;
        expect(stalePlayer).toBeDefined();
        expect(reportPlayback).toBeDefined();
        await act(async () => {
          stalePlayer?.(4, false);
          await settle();
        });
        expect(validations).toEqual(["token-1"]);
        await act(async () => {
          reportPlayback?.(4, false);
          await settle();
        });
        expect(validations).toEqual(["token-1", "token-3"]);
        expect(
          document
            .querySelector("[data-failure]")
            ?.getAttribute("data-failure"),
        ).toBe("unsupported_codec");
        expect(document.querySelector("[role=alert]")?.textContent).toBe(
          m.media_unsupported_codec_description(),
        );
        expect(revoked).toEqual(["token-1", "token-2", "token-3"]);
        // An older host now serves the same copy. The previous source is
        // retired and the embedded viewer presents a capability reason.
        playbackSupported = false;
        await act(async () => {
          publish?.({
            name: "runtime:refresh",
            payload: { projectPath: project, spaces: [space] },
          });
          await settle();
        });
        await act(settle);
        expect(
          document
            .querySelector("[data-failure]")
            ?.getAttribute("data-failure"),
        ).toBe("capability_unavailable");
        expect(document.querySelector("[role=alert]")?.textContent).toBe(
          m.runtime_error_remote_surface_update_host(),
        );
        expect(document.querySelector("[data-source]")).toBeNull();
      }
      await act(async () => {
        root.unmount();
        await settle();
      });
      expect(revoked).toEqual(
        playback ? ["token-1", "token-2", "token-3"] : ["token-1", "token-2"],
      );
    } finally {
      if (playback) setActiveCopySession(undefined);
      clearNativeMocks();
      for (const [key, descriptor] of previous) {
        if (descriptor) Object.defineProperty(globalThis, key, descriptor);
        else Reflect.deleteProperty(globalThis, key);
      }
      dom.window.close();
    }
  },
);
