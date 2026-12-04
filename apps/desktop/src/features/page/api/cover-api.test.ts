import { test, expect } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { completeDetachedCoverMetadata } from "./cover-api";
import type { Page } from "../model/types";

test("detached cover metadata cannot use a later copy admission without explicit original-owner verification", async () => {
  const prior = globalThis.window;
  const dom = new JSDOM("");
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const projectPath = 'svode-remote:["fixture-machine","original"]';
  const canonical = "Plan/README.md";
  const asset = "Plan/cover.png";
  const page: Page = {
    path: "Plan.md",
    body: "Body",
    meta: {
      title: "Plan",
      icon: null,
      created: "",
      updated: "",
      extra: {},
      cover: { type: "color", value: "green" },
    },
  };
  const calls: Array<{ operation: string; params: Record<string, unknown> }> =
    [];
  let assetPresent = false;
  let current = structuredClone({ ...page, path: canonical });
  let active = true;
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const request = (
        args as {
          request: {
            type: string;
            operation: string;
            params: Record<string, unknown>;
          };
        }
      ).request;
      calls.push({ operation: request.operation, params: request.params });
      if (request.operation === "read_page") return current;
      if (request.operation === "content_source_issue")
        return {
          capabilityToken: "cover-proof",
          sourceSpacePath: projectPath,
          sourcePath: assetPresent ? asset : "other.png",
          sizeBytes: 20,
        };
      if (request.operation === "content_source_revoke") return null;
      if (request.operation === "update_page_field") {
        current = {
          ...current,
          meta: {
            ...current.meta,
            cover: request.params.value as Page["meta"]["cover"],
          },
        };
        return current;
      }
      throw new Error(request.operation);
    },
    { rawRuntimeRequests: true },
  );
  const input = {
    projectPath,
    spacePath: projectPath,
    spaceId: null,
    page,
    result: {
      contentPath: canonical,
      attachmentPath: asset,
      markdownUrl: "cover.png",
      coverPath: asset,
      fileName: "cover.png",
      mime: "image/png",
      sizeBytes: 20,
      changedPaths: [canonical, asset],
    },
    copySession: 17,
    explicitRetry: false,
    isOriginalProjectAvailable: () => active,
  };
  try {
    setActiveCopySession(18); // Reopened copy, old outcome can return here.
    await expect(completeDetachedCoverMetadata(input)).rejects.toThrow(
      "unavailable",
    );
    expect(calls).toHaveLength(0);
    await expect(
      completeDetachedCoverMetadata({ ...input, explicitRetry: true }),
    ).rejects.toThrow("no longer present");
    expect(calls.map((call) => call.operation)).toEqual([
      "read_page",
      "content_source_issue",
      "content_source_revoke",
    ]);
    assetPresent = true;
    await completeDetachedCoverMetadata({ ...input, explicitRetry: true });
    expect(calls.at(-1)?.params).toMatchObject({
      filePath: canonical,
      field: "cover",
      value: { type: "image", path: asset, position: 50 },
    });
    expect(
      calls.filter((call) => call.operation === "update_page_field"),
    ).toHaveLength(1);
    // Idempotent retry does not send another metadata write, nor import.
    await completeDetachedCoverMetadata({ ...input, explicitRetry: true });
    expect(
      calls.filter((call) => call.operation === "update_page_field"),
    ).toHaveLength(1);
    active = false;
    await expect(
      completeDetachedCoverMetadata({ ...input, explicitRetry: true }),
    ).rejects.toThrow("unavailable");
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: prior,
    });
    dom.window.close();
  }
});

test("root, inline root and Collection README recovery verify the exact Space-relative image", async () => {
  const prior = globalThis.window;
  const dom = new JSDOM("");
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  try {
    const projectPath = 'svode-remote:["fixture-machine","original"]';
    for (const [spacePath, spaceId, path, asset] of [
      [projectPath, null, "README.md", "cover.png"],
      [
        'svode-remote:["fixture-machine","original","space","notes"]',
        'svode-remote:["fixture-machine","original","space","notes"]',
        "README.md",
        "cover.png",
      ],
      [projectPath, null, "Tasks/README.md", "Tasks/cover.png"],
    ] as const) {
      const page: Page = {
        path,
        body: "Body",
        meta: {
          title: "Fixture",
          icon: null,
          created: "",
          updated: "",
          extra: {},
        },
      };
      let writes = 0,
        issued = 0,
        revoked = 0;
      mockNativeIpc(
        (command, args) => {
          expect(command).toBe("runtime_request");
          const { request } = args as {
            request: { operation: string; params: Record<string, unknown> };
          };
          if (request.operation === "read_page") return page;
          if (request.operation === "content_source_issue") {
            issued++;
            expect(request.params).toMatchObject({
              projectPath,
              spaceId,
              targetPath: asset,
              kind: "image",
            });
            return {
              capabilityToken: "identity-proof",
              sourceSpacePath: spacePath,
              sourcePath: asset,
              sizeBytes: 20,
            };
          }
          if (request.operation === "content_source_revoke") {
            revoked++;
            return null;
          }
          if (request.operation === "update_page_field") {
            writes++;
            expect(request.params).toMatchObject({
              space: spacePath,
              filePath: path,
              field: "cover",
              value: { type: "image", path: asset, position: 50 },
            });
            return page;
          }
          throw new Error(request.operation);
        },
        { rawRuntimeRequests: true },
      );
      setActiveCopySession(18);
      await completeDetachedCoverMetadata({
        projectPath,
        spacePath,
        spaceId,
        page,
        result: {
          contentPath: path,
          attachmentPath: asset,
          markdownUrl: "cover.png",
          coverPath: asset,
          fileName: "cover.png",
          mime: "image/png",
          sizeBytes: 20,
          changedPaths: [asset],
        },
        copySession: 17,
        explicitRetry: true,
        isOriginalProjectAvailable: () => true,
      });
      expect([issued, revoked, writes]).toEqual([1, 1, 1]);
      clearNativeMocks();
    }
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: prior,
    });
    dom.window.close();
  }
});
