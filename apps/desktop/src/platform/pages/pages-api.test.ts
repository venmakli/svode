import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";

import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

import { makeRelativePageLink, resolvePageLink } from "./page-links-api";
import { createPage, readPage, writePage } from "./pages-api";

test("Page adapters send requests through the runtime and preserve legacy failures", async () => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://localhost/",
  });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const calls: Array<{ command: string; args: unknown }> = [];
  const fenced = {
    class: "operation",
    code: "routine_startup_recovery_fenced",
    evidence: null,
  };
  const stale = { kind: "source_stale", path: "Page.md", message: "Reload" };
  mockNativeIpc(
    (command, args) => {
      const { request } = args as {
        request: {
          type: string;
          operation: string;
          params: Record<string, unknown>;
        };
      };
      calls.push({ command, args: request.params });
      expect(request.type).toBe("call");

      switch (request.operation) {
        case "create_page":
          return {
            body: "",
            meta: {
              created: "",
              extra: {},
              icon: null,
              title: "Page",
              updated: "",
            },
            path: "Page.md",
          };
        case "make_relative_link":
          return "../Target.md";
        case "resolve_doc_link":
          return {
            exists: true,
            spaceName: "Space",
            status: "ready",
            targetPath: "Target.md",
            targetSpaceId: "space",
            targetSpacePath: "/project/space",
          };
        case "write_page_body":
          throw { class: "operation", code: "source_stale", evidence: stale };
        case "read_page":
          if (request.params.path === "README.md") throw fenced;
          throw {
            class: "operation",
            code: "file_not_found",
            evidence: "File not found: Page.md",
          };
        default:
          throw new Error(`Unexpected runtime operation: ${request.operation}`);
      }
    },
    { rawRuntimeRequests: true },
  );

  try {
    const page = await createPage({
      space: "/project/space",
      parentPath: null,
      title: "Page",
      projectPath: "/project",
    });
    const relative = await makeRelativePageLink({
      sourcePagePath: "/project/space/Source.md",
      targetPagePath: "/project/space/Target.md",
    });
    const resolved = await resolvePageLink({
      projectPath: "/project",
      sourceSpaceId: "space",
      sourcePath: "Source.md",
      url: "./Target.md",
    });

    expect(page.path).toBe("Page.md");
    expect(relative).toBe("../Target.md");
    expect(resolved.targetPath).toBe("Target.md");
    await expect(
      writePage({
        space: "/project/space",
        projectPath: "/project",
        path: "Page.md",
        content: "draft",
        sourceVersion: "v1",
      }),
    ).rejects.toEqual(stale);
    await expect(readPage("/project/space", "Page.md")).rejects.toBe(
      "File not found: Page.md",
    );

    expect(calls.map((call) => call.command)).toEqual(
      Array(5).fill("runtime_request"),
    );
    expect(calls[1]?.args).toEqual({
      sourceDocPath: "/project/space/Source.md",
      targetDocPath: "/project/space/Target.md",
    });
    expect(calls[3]?.args).toMatchObject({ sourceVersion: "v1" });
    const refusal = await readPage("/project/space", "README.md").catch(
      (error: unknown) => error,
    );
    expect(refusal).toBeInstanceOf(Error);
    expect((refusal as Error).cause).toEqual(fenced);
    expect((refusal as Error).message.length).toBeGreaterThan(0);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
