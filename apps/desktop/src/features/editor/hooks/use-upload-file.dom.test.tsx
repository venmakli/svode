import * as bunTest from "bun:test";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useLayoutEffect } from "react";
import { createRoot } from "react-dom/client";
import { JSDOM } from "jsdom";

// The toast and module mocks must not reach other test files of the process.
const isolated = process.env.SVODE_EDITOR_UPLOAD_DOM === "1";
if (!isolated) {
  test("editor file insertion refusal DOM", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_EDITOR_UPLOAD_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 60_000);
}
const domTest = (isolated ? test : () => undefined) as typeof test;

const toastErrors: string[] = [];
let importRefusal: unknown = null;
let input: unknown;
let result: () => Promise<unknown> = () => Promise.reject(importRefusal);
let documentPath = "Plan.md";
let nativeSource: string | null = "/Users/me/photo.png";
let adopted: string[] = [];

if (isolated) {
  const dom = new JSDOM("<!doctype html><div id='app'></div>", {
    url: "http://localhost/",
  });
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
  const { mock } = bunTest;
  const realSonner = await import("sonner");
  mock.module("sonner", () => ({
    ...realSonner,
    toast: Object.assign(() => undefined, realSonner.toast, {
      loading: () => 1,
      dismiss: () => undefined,
      error: (message: string) => {
        toastErrors.push(message);
      },
    }),
  }));
  mock.module("../api/editor-media-api", () => ({
    importEditorMediaAsset: (value: unknown) => {
      input = value;
      return result();
    },
    sourcePathForEditorMediaFile: () => nativeSource,
  }));
  mock.module("./use-resolved-asset-url", () => ({
    useEditorDocumentContext: () => ({
      documentPath,
      projectPath: "/project",
      sourceSpaceId: null,
      onDocumentPathChange: (path: string) => adopted.push(path),
    }),
  }));
}

domTest(
  "a refused file insertion shows the text of the attachments surface",
  async () => {
    const { useUploadFile } = await import("./use-upload-file");
    const { setLocale } = await import("@/paraglide/runtime");
    let upload: ((file: File) => Promise<unknown>) | null = null;
    function Harness({
      onUpload,
    }: {
      onUpload(value: (file: File) => Promise<unknown>): void;
    }) {
      onUpload(useUploadFile().uploadFile);
      return null;
    }
    const root = createRoot(document.getElementById("app")!);
    await act(async () =>
      root.render(
        <Harness
          onUpload={(value) => {
            upload = value;
          }}
        />,
      ),
    );
    const insert = () =>
      act(async () => {
        await upload!(new File(["png"], "photo.png", { type: "image/png" }));
      });

    try {
      importRefusal = {
        kind: "lfs_not_ready",
        reason: "lfs_tooling_unavailable",
        code: "LFS_TOOLING_UNAVAILABLE",
        message: "Git LFS route is not ready: git-lfs is not installed",
      };
      await insert();
      setLocale("ru", { reload: false });
      try {
        await insert();
      } finally {
        setLocale("en", { reload: false });
      }
      importRefusal = "Storage: the source file cannot be read";
      await insert();

      expect(toastErrors).toEqual([
        "File not added: Git LFS is not ready on this device — install git-lfs or reinstall Svode",
        "Файл не добавлен: Git LFS не готов на этом устройстве — установите git-lfs или переустановите Svode",
        "File not added: Storage: the source file cannot be read",
      ]);
    } finally {
      await act(async () => root.unmount());
    }
  },
);

domTest(
  "a pasted File imports the original Page but never retargets the later visible Page",
  async () => {
    const { useUploadFile } = await import("./use-upload-file");
    let upload: ((file: File) => Promise<unknown>) | null = null;
    let settle: (value: unknown) => void = () => undefined;
    result = () =>
      new Promise((resolve) => {
        settle = resolve;
      });
    nativeSource = null;
    documentPath = "Plan.md";
    adopted = [];
    function Harness() {
      const operation = useUploadFile().uploadFile;
      useLayoutEffect(() => {
        upload = operation;
      }, [operation]);
      return null;
    }
    const root = createRoot(document.getElementById("app")!);
    const file = new File(["synthetic"], "guide.pdf", {
      type: "application/pdf",
    });
    try {
      await act(async () => root.render(<Harness />));
      let pending!: Promise<unknown>;
      await act(async () => {
        pending = upload!(file);
      });
      expect(input).toMatchObject({
        projectPath: "/project",
        spaceId: null,
        contentPath: "Plan.md",
        file,
      });
      documentPath = "Later.md";
      await act(async () => root.render(<Harness />));
      await act(async () => {
        settle({
          contentPath: "Plan/README.md",
          attachmentPath: "Plan/guide.pdf",
          markdownUrl: "guide.pdf",
          fileName: "guide.pdf",
          sizeBytes: 9,
          mime: "application/pdf",
        });
        await pending;
      });
      expect(await pending).toBeUndefined();
      expect(adopted).toEqual([]);
    } finally {
      await act(async () => root.unmount());
      result = () => Promise.reject(importRefusal);
      nativeSource = "/Users/me/photo.png";
      documentPath = "Plan.md";
    }
  },
);

domTest(
  "an unmounted editor never hands off its completed source to a new editor",
  async () => {
    const { useUploadFile } = await import("./use-upload-file");
    let upload: ((file: File) => Promise<unknown>) | null = null;
    let settle: (value: unknown) => void = () => undefined;
    let completed = 0;
    result = () =>
      new Promise((resolve) => {
        settle = resolve;
      });
    documentPath = "Plan.md";
    adopted = [];
    function Harness() {
      const operation = useUploadFile({
        onUploadComplete: () => completed++,
      }).uploadFile;
      useLayoutEffect(() => {
        upload = operation;
      }, [operation]);
      return null;
    }
    const element = document.getElementById("app")!;
    let root = createRoot(element);
    try {
      await act(async () => root.render(<Harness />));
      let oldResult!: Promise<unknown>;
      await act(async () => {
        oldResult = upload!(new File(["pdf"], "guide.pdf"));
      });
      await act(async () => root.unmount());
      documentPath = "Later.md";
      root = createRoot(element);
      await act(async () => root.render(<Harness />));
      const confirmed = {
        contentPath: "Plan/README.md",
        attachmentPath: "Plan/guide.pdf",
        markdownUrl: "guide.pdf",
        fileName: "guide.pdf",
        sizeBytes: 3,
        mime: "application/pdf",
      };
      await act(async () => {
        settle(confirmed);
        await oldResult;
      });
      expect(await oldResult).toBeUndefined();
      expect(adopted).toEqual([]);
      expect(completed).toBe(0);
    } finally {
      await act(async () => root.unmount());
      result = () => Promise.reject(importRefusal);
      documentPath = "Plan.md";
    }
  },
);
