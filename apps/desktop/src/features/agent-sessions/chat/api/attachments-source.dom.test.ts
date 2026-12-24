import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { JSDOM } from "jsdom";
import { testFetch } from "@/shared/testing/fetch";

if (process.env.SVODE_ATTACHMENT_SOURCE_DOM !== "1") {
  test("attachment preview source routing", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_ATTACHMENT_SOURCE_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 30_000);
} else {
  const dom = new JSDOM("", { url: "http://localhost/" });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });
  const state = {
    activeRootPath: "/selected-alias",
    rootSpaces: [{ id: "root", path: "/selected-alias" }],
    spaces: [{ id: "child", path: "/selected-alias/notes" }],
  };
  mock.module("@/features/space", () => ({
    getSpaceSnapshot: () => state,
  }));
  const { setActiveHostOwnedProject } =
    await import("@/platform/runtime/copy-address");
  const { mockNativeIpc, clearNativeMocks } =
    await import("@/platform/native/testing");
  const { attachmentExists, forkAttachment, localPathKind, readImagePreview } =
    await import("./attachments");
  const calls: { command: string; args: Record<string, unknown> }[] = [];
  let refused = false;
  mockNativeIpc((command, args) => {
    calls.push({ command, args: args as Record<string, unknown> });
    if (command === "project_path_kind")
      return { kind: "file", readable: true };
    if (command === "content_source_issue") {
      if (refused) throw { class: "address_denied" };
      return {
        capabilityToken: "host-photo",
        sizeBytes: 3,
        mimeType: "image/png",
      };
    }
    if (command === "content_source_revoke") return null;
    if (command === "attachments_inspect_import_source")
      return { sizeBytes: 3 };
    if (command === "read_file_for_upload")
      return { bytes: [1, 2, 3], name: "device.png", mimeType: "image/png" };
    if (command === "path_exists") return true;
    throw new Error(`unexpected ${command}`);
  });
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc: (path: string, protocol: string) => string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;
  const fetched: string[] = [];
  globalThis.fetch = testFetch((request) => {
    fetched.push(String(request));
    return Promise.resolve(new Response(new Uint8Array([4, 5, 6])));
  });

  test("a fork admits only paths checked by the active project, without reading bytes", async () => {
    const project = state.activeRootPath;
    const path = project + "/notes/photo.png";
    expect(await forkAttachment("/other", path, "photo")).toBeNull();
    expect(await forkAttachment(project, "/external/photo.png", "photo")).toBeNull();
    expect(await forkAttachment(project, project + "/../private", "private")).toBeNull();
    expect(await forkAttachment(project, path, "photo")).toEqual({
      path, name: "photo", source: "host", sourceProject: project,
    });
    expect(calls).toEqual([{ command: "project_path_kind", args: { projectPath: project, path } }]);
    calls.length = 0;
  });

  test("prepared source probes/preview are Host-owned, explicit device bytes stay local, refusal cannot fall back", async () => {
    const path = "/selected-alias/notes/photo.png";
    setActiveHostOwnedProject(state.activeRootPath);
    try {
      expect(await localPathKind(path)).toBe("file");
      expect(await attachmentExists(path, false, state.activeRootPath)).toBe(
        true,
      );
      const blob = await readImagePreview(path, false, state.activeRootPath);
      expect(Array.from(new Uint8Array(await blob!.arrayBuffer()))).toEqual([
        4, 5, 6,
      ]);
      expect(fetched).toEqual(["svode-content://localhost/host-photo"]);
      expect(calls).toEqual([
        {
          command: "project_path_kind",
          args: { projectPath: state.activeRootPath, path },
        },
        {
          command: "project_path_kind",
          args: { projectPath: state.activeRootPath, path },
        },
        {
          command: "content_source_issue",
          args: {
            projectPath: state.activeRootPath,
            spaceId: "child",
            targetPath: "photo.png",
            kind: "image",
          },
        },
        {
          command: "content_source_revoke",
          args: {
            projectPath: state.activeRootPath,
            capabilityToken: "host-photo",
          },
        },
      ]);
      calls.length = 0;
      expect(await attachmentExists(path, false, "/other")).toBe(false);
      expect(await readImagePreview(path, false, "/other")).toBeNull();
      expect(calls).toEqual([]);
      refused = true;
      await expect(readImagePreview(path)).rejects.toBeDefined();
      expect(calls.map((call) => call.command)).toEqual([
        "content_source_issue",
      ]);
      calls.length = 0;
      const device = await readImagePreview("/outside/device.png", true);
      expect(Array.from(new Uint8Array(await device!.arrayBuffer()))).toEqual([
        1, 2, 3,
      ]);
      expect(calls.map((call) => call.command)).toEqual([
        "attachments_inspect_import_source",
        "read_file_for_upload",
      ]);
    } finally {
      setActiveHostOwnedProject(undefined);
      clearNativeMocks();
      dom.window.close();
    }
  });
}
