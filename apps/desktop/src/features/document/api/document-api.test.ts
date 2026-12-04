import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { inspectAgentContextSkillDocument } from "@/platform/agent-context/agent-context-api";
import {
  documentExternalOpenTarget,
  loadDocumentDescriptor,
  loadDocumentBytes,
  releaseDocumentSource,
} from "./document-api";

test("Skill document reads a scoped capability and releases that exact source", async () => {
  const previousWindow = globalThis.window,
    previousFetch = globalThis.fetch;
  const dom = new JSDOM("", { url: "http://localhost/" });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const calls: Array<{ command: string; args: unknown }> = [];
  mockNativeIpc((command, args) => {
    calls.push({ command, args });
    if (command === "content_source_issue")
      return {
        format: "pdf",
        generation: "g1",
        sizeBytes: 4,
        modifiedAt: "2026-10-15T08:00:00Z",
        capabilityToken: "token",
      };
    if (command === "content_source_revoke") return null;
    throw new Error(command);
  });
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, protocol: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;
  globalThis.fetch = (async (url) => {
    expect(url).toBe("svode-content://localhost/token");
    return new Response(new Uint8Array([37, 80, 68, 70]));
  }) as typeof fetch;
  try {
    const target = {
      kind: "local" as const,
      path: "assets/guide.pdf",
      inspect: () =>
        inspectAgentContextSkillDocument(
          "/project",
          null,
          "skill:review",
          "assets/guide.pdf",
        ),
      read: async () => {
        throw new Error("Legacy read must not run");
      },
      externalOpen: {
        listApps: async () => [],
        open: async () => undefined,
        preferenceKey: "pdf",
      },
    };
    const descriptor = await loadDocumentDescriptor(target);
    expect([...(await loadDocumentBytes(target, descriptor))]).toEqual([
      37, 80, 68, 70,
    ]);
    expect(
      documentExternalOpenTarget(target, () => undefined).reveal,
    ).toBeUndefined();
    globalThis.fetch = (async (_url: Parameters<typeof fetch>[0]) =>
      Response.json(
        {
          class: "operation",
          code: "content_source",
          evidence: { kind: "source_changed", message: "Source changed" },
        },
        { status: 404 },
      )) as typeof fetch;
    await expect(loadDocumentBytes(target, descriptor)).rejects.toMatchObject({
      kind: "source_changed",
    });
    globalThis.fetch = (async (_url: Parameters<typeof fetch>[0]) =>
      Response.json(
        {
          class: "address_denied",
        },
        { status: 404 },
      )) as typeof fetch;
    await expect(loadDocumentBytes(target, descriptor)).rejects.toMatchObject({
      kind: "source_changed",
    });

    await releaseDocumentSource(descriptor);
    expect(calls).toEqual([
      {
        command: "content_source_issue",
        args: {
          projectPath: "/project",
          spaceId: null,
          targetPath: "assets/guide.pdf",
          kind: "skill_document",
          itemId: "skill:review",
        },
      },
      {
        command: "content_source_revoke",
        args: { projectPath: "/project", capabilityToken: "token" },
      },
    ]);
  } finally {
    globalThis.fetch = previousFetch;
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
