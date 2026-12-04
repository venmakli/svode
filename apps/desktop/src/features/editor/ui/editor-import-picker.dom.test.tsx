import * as bunTest from "bun:test";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { JSDOM } from "jsdom";
import { act, useLayoutEffect } from "react";
import { createRoot } from "react-dom/client";
import type { MediaAdapter } from "@/components/ui/media-adapter";
import { resolveEditorAssetContext } from "../lib/editor-asset-context";

const isolated = process.env.SVODE_EDITOR_PICKER_FENCE === "1";
if (!isolated)
  test("captured original picker DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_EDITOR_PICKER_FENCE: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
  });
const domTest = (isolated ? test : () => undefined) as typeof test;
let select: (files: File[]) => void = () => undefined;
const calls: unknown[] = [];
const flushes: string[] = [];
if (isolated) {
  const dom = new JSDOM("<div id='app'></div>", { url: "http://localhost/" });
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    navigator: dom.window.navigator,
    HTMLElement: dom.window.HTMLElement,
    Element: dom.window.Element,
    Node: dom.window.Node,
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
  bunTest.mock.module("sonner", () => ({
    toast: {
      loading: () => 1,
      dismiss: () => {},
      success: () => {},
      error: () => {},
    },
  }));
  bunTest.mock.module("@/platform/filesystem/native-file-picker", () => ({
    pickManagedMediaFiles: () =>
      new Promise<File[]>((resolve) => {
        select = resolve;
      }),
    managedSourcePathForFile: () => "/device/guide.pdf",
    filesToFileList: () => {},
  }));
  bunTest.mock.module("@/platform/attachments/attachments-api", () => ({
    captureManagedImportCopy: () => undefined,
    requireManagedImportCapability: async () => {},
    importManagedAttachment: async (value: unknown) => {
      calls.push(value);
      return {
        contentPath: "Plan/README.md",
        attachmentPath: "Plan/guide.pdf",
        markdownUrl: "guide.pdf",
        fileName: "guide.pdf",
        sizeBytes: 3,
        mime: "application/pdf",
      };
    },
  }));
  bunTest.mock.module("../hooks/use-resolved-asset-url", () => ({
    EditorAssetResolveProvider: ({ children }: { children: React.ReactNode }) =>
      children,
    useResolvedAssetUrl: () => undefined,
    useResolvedAssetPlayback: () => ({}),
    useEditorDocumentContext: () => null,
    useResolvedEditorDocumentContext: resolveEditorAssetContext,
  }));
}

domTest(
  "picker selection after Page switch imports original bytes without returning placeholders",
  async () => {
    const { EditorMediaAdapterProvider } =
      await import("./editor-media-adapter-provider");
    const { useMediaAdapter } = await import("@/components/ui/media-adapter");
    let adapter: MediaAdapter | null = null;
    let adopted = 0;
    function Capture() {
      const value = useMediaAdapter();
      useLayoutEffect(() => {
        adapter = value;
      }, [value]);
      return null;
    }
    function surface(path: string) {
      return (
        <EditorMediaAdapterProvider
          documentPath={path}
          projectPath="/project"
          spacePath="/project"
          spaceId={null}
          prepareManagedImport={async () => {
            flushes.push(path);
          }}
          onDocumentPathChange={() => {
            adopted++;
          }}
        >
          <Capture />
        </EditorMediaAdapterProvider>
      );
    }
    const root = createRoot(document.getElementById("app")!);
    try {
      await act(async () => root.render(surface("Plan.md")));
      let picked!: Promise<File[]>;
      await act(async () => {
        picked = adapter!.pickFiles("file");
      });
      expect(flushes).toEqual(["Plan.md"]);
      await act(async () => root.render(surface("Later.md")));
      await act(async () => {
        select([new File(["pdf"], "guide.pdf")]);
        await picked;
      });
      expect(await picked).toEqual([]);
      expect(calls).toEqual([
        {
          projectPath: "/project",
          spaceId: null,
          contentPath: "Plan.md",
          copySession: undefined,
          signal: expect.any(AbortSignal),
          sourcePath: "/device/guide.pdf",
          fileName: "guide.pdf",
        },
      ]);
      expect(adopted).toBe(0);
    } finally {
      await act(async () => root.unmount());
    }
  },
);
