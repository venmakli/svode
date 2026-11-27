import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";

import { searchProjectFiles } from "@/platform/filesystem/path-api";
import {
  getKnowledgeSnapshot,
  repairKnowledgeIndex,
} from "@/platform/knowledge/knowledge-api";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { countBrokenLinks, reindexProject } from "@/platform/space/space-api";

import { searchProjectPagesByTitle } from "./search-api";

test("index adapters send the project and search parameters through the runtime", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });

  const projectPath = "/registered-project";
  const project = { projectPath };
  const byTitle = {
    projectPath,
    query: "Roadmap",
    limit: 8,
    scope: { kind: "space", spaceId: "notes" },
  } as const;
  const knowledge = {
    projectPath,
    scope: { kind: "space" as const, spaceId: "notes" },
    query: "Roadmap",
    filters: { nodeKinds: ["page" as const] },
    nodeOffset: 5,
    edgeLimit: 20,
  };
  const fileError = {
    kind: "path_not_accessible",
    message: `Path not accessible: ${projectPath}`,
  };
  const requests: unknown[] = [];
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request } = args as {
        request: { operation: string };
      };
      requests.push(request);
      if (request.operation === "search_project_files") {
        throw { class: "operation", code: fileError.kind, evidence: fileError };
      }
      return null;
    },
    { rawRuntimeRequests: true },
  );

  try {
    await searchProjectPagesByTitle(byTitle);
    await getKnowledgeSnapshot(knowledge);
    await repairKnowledgeIndex(projectPath);
    await reindexProject(projectPath);
    await countBrokenLinks(projectPath);
    await expect(searchProjectFiles(projectPath, "report", 8)).rejects.toEqual(
      fileError,
    );
    expect(requests).toEqual([
      {
        type: "call",
        operation: "search_project_pages_by_title",
        params: byTitle,
      },
      { type: "call", operation: "get_knowledge_documents", params: knowledge },
      { type: "call", operation: "reindex_project", params: project },
      { type: "call", operation: "reindex_project", params: project },
      { type: "call", operation: "count_broken_links", params: project },
      {
        type: "call",
        operation: "search_project_files",
        params: { projectPath, query: "report", limit: 8 },
      },
    ]);
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
