import { expect, test } from "bun:test";
import {
  createEditorImportIntent,
  editorImportIntentFor,
  rememberEditorImportFiles,
  runEditorImport,
} from "./editor-import-intent";
import type { ResolvedEditorDocumentContext } from "./editor-asset-context";

const context = (path: string): ResolvedEditorDocumentContext => ({
  projectPath: "/project",
  spacePath: "/project",
  spaceId: null,
  sourceSpaceId: null,
  documentPath: path,
  documentAbsPath: "/project/" + path,
});
test("picker batch remains on its original Page and shares the canonical handoff", async () => {
  let flushes = 0;
  const original = {
    ...context("Plan.md"),
    prepareManagedImport: async () => {
      flushes++;
    },
  };
  const intent = createEditorImportIntent(original);
  const files = [new File(["a"], "a.pdf"), new File(["b"], "b.pdf")];
  rememberEditorImportFiles(files, intent);
  const first = editorImportIntentFor(files[0]!, context("Later.md"));
  const second = editorImportIntentFor(files[1]!, context("Later.md"));
  expect(first.context.documentPath).toBe("Plan.md");
  expect(second).toBe(first);
  const paths: string[] = [];
  const run = (value: typeof intent) =>
    runEditorImport(value, async (path) => {
      paths.push(path);
      return { contentPath: "Plan/README.md" };
    });
  await Promise.all([run(first), run(second)]);
  expect(flushes).toBe(1);
  expect(paths).toEqual(["Plan.md", "Plan/README.md"]);
});
test("an unknown batch outcome is not a signal to retry a later file", async () => {
  const intent = createEditorImportIntent(context("Plan.md"));
  const first = runEditorImport(intent, async () => {
    throw new Error("outcome unknown");
  });
  let replayed = false;
  const second = runEditorImport(intent, async () => {
    replayed = true;
    return { contentPath: "Plan.md" };
  });
  await expect(first).rejects.toThrow("outcome unknown");
  await expect(second).rejects.toThrow("outcome unknown");
  expect(replayed).toBe(false);
});
