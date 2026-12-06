import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createTestDom } from "@/shared/testing/dom";
import type { EditorAssetResolveContext } from "../lib/editor-asset-context";

if (process.env.SVODE_EDITOR_NATIVE_OPEN_TEST !== "1") {
  test("editor native media source boundary", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_EDITOR_NATIVE_OPEN_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  });
} else {
  await createTestDom();
  const realSpace = await import("@/features/space");
  const originalSnapshot = realSpace.getSpaceSnapshot;
  let projectPath: string | null = "/project";
  let epoch = 1;
  mock.module("@/features/space", () => ({
    ...realSpace,
    getSpaceSnapshot: () => ({
      ...originalSnapshot(),
      activeRootPath: projectPath,
    }),
    getRootOpeningEpoch: () => epoch,
  }));
  const { setActiveHostOwnedProject, setActiveCopySession } =
    await import("@/platform/runtime/copy-address");
  const { RuntimeCapabilityUnavailableError, RuntimeCopySupersededError } =
    await import("@/platform/runtime/client");
  const { mockNativeIpc } = await import("@/platform/native/testing");
  const { createEditorMediaOpener, openEditorMediaUrl } =
    await import("./editor-media-api");
  const calls: { command: string; args: unknown }[] = [];
  mockNativeIpc((command, args) => {
    calls.push({ command, args });
  });
  const context: EditorAssetResolveContext = {
    projectPath: "/project",
    spacePath: "/project/docs",
    spaceId: "docs-id",
    documentPath: "nested/Guide.md",
  };
  function prepared() {
    calls.length = 0;
    projectPath = "/project";
    setActiveHostOwnedProject(projectPath);
    setActiveCopySession(11);
    epoch++;
  }

  test("prepared file and asset URIs have no proved device authority even at the identical physical path", async () => {
    prepared();
    for (const url of [
      "file:///project/docs/nested/photo.png",
      "asset://localhost/project/docs/nested/photo.png",
      "file:///foreign/docs/nested/photo.png",
      "asset://localhost/foreign/docs/nested/photo.png",
      "FILE:///project/docs/nested/photo.png",
    ]) {
      await expect(openEditorMediaUrl(url, context)).rejects.toBeInstanceOf(
        RuntimeCapabilityUnavailableError,
      );
    }
    await expect(
      openEditorMediaUrl("file:///project/docs/nested/photo.png"),
    ).rejects.toBeInstanceOf(RuntimeCapabilityUnavailableError);
    expect(calls).toEqual([]);
  });

  test("same-project portable asset opens through the existing exact source proof only", async () => {
    prepared();
    await openEditorMediaUrl("photo.png", context);
    await openEditorMediaUrl("/project/docs/assets/photo.png", context);
    expect(calls).toEqual([
      {
        command: "open_asset_external",
        args: {
          projectPath: "/project",
          spaceId: "docs-id",
          documentPath: "nested/Guide.md",
          assetPath: "photo.png",
        },
      },
      {
        command: "open_asset_external",
        args: {
          projectPath: "/project",
          spaceId: "docs-id",
          documentPath: "nested/Guide.md",
          assetPath: "../assets/photo.png",
        },
      },
    ]);
    calls.length = 0;
    await expect(
      openEditorMediaUrl("/foreign/docs/assets/photo.png", context),
    ).rejects.toBeInstanceOf(RuntimeCapabilityUnavailableError);
    expect(calls).toEqual([]);
  });

  test("captured editor context cannot reopen through a new copy, stale Page, or legacy marker removal", async () => {
    prepared();
    const old = createEditorMediaOpener(context);
    setActiveCopySession(12);
    for (const url of [
      "photo.png",
      "file:///project/docs/nested/photo.png",
      "asset://localhost/project/docs/nested/photo.png",
    ]) {
      await expect(old(url)).rejects.toBeInstanceOf(RuntimeCopySupersededError);
    }
    setActiveHostOwnedProject(undefined);
    await expect(
      old("file:///project/docs/nested/photo.png"),
    ).rejects.toBeInstanceOf(RuntimeCopySupersededError);
    prepared();
    const oldPage = createEditorMediaOpener(context);
    const current = false;
    await expect(oldPage("photo.png", current)).rejects.toBeInstanceOf(
      RuntimeCopySupersededError,
    );
    await expect(
      oldPage("asset://localhost/project/docs/nested/photo.png", current),
    ).rejects.toBeInstanceOf(RuntimeCopySupersededError);
    const oldOpening = createEditorMediaOpener(context);
    epoch++;
    await expect(oldOpening("photo.png")).rejects.toBeInstanceOf(
      RuntimeCopySupersededError,
    );
    projectPath = "/foreign";
    setActiveHostOwnedProject(projectPath);
    await expect(
      openEditorMediaUrl("file:///project/docs/nested/photo.png", context),
    ).rejects.toBeInstanceOf(RuntimeCopySupersededError);
    await expect(
      openEditorMediaUrl("photo.png", context),
    ).rejects.toBeInstanceOf(RuntimeCopySupersededError);
    expect(calls).toEqual([]);
  });

  test("non-local external links and original same-machine legacy device paths retain the shell action", async () => {
    prepared();
    const external = [
      "https://example.invalid/photo.png",
      "data:image/png;base64,AA==",
      "blob:http://localhost/id",
    ];
    for (const url of external) await openEditorMediaUrl(url, context);
    setActiveHostOwnedProject(undefined);
    setActiveCopySession(undefined);
    epoch++;
    const legacy = [
      "file:///device/photo.png",
      "asset://localhost/device/photo.png",
    ];
    for (const url of legacy) await openEditorMediaUrl(url, context);
    projectPath = null;
    await openEditorMediaUrl("file:///device/picked.png");
    expect(calls.map((call) => call.command)).toEqual(
      Array(6).fill("plugin:shell|open"),
    );
    expect(calls.map((call) => (call.args as { path: string }).path)).toEqual([
      ...external,
      ...legacy,
      "file:///device/picked.png",
    ]);
  });
}
