import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";

import { createAgentContextSkillMediaSource } from "@/platform/agent-context/agent-context-api";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

import { heldSvgSnapshot } from "./held-svg";
import { loadMediaSource, mediaExternalOpenTarget } from "./media-api";

test("held snapshots have no external target and honor SVG byte and raster limits before viewing", async () => {
  for (const [width, height] of [
    [15_000, 400],
    [16_385, 100],
    [10_000, 5_000],
  ]) {
    const target = {
      kind: "held" as const,
      ...heldSvgSnapshot("Mermaid", { xml: "<svg/>", width, height }),
    };
    expect(
      mediaExternalOpenTarget(target, {
        beforeOpen: async () => {},
        onAttempt() {},
      }),
    ).toBeNull();
    const { source, release } = await loadMediaSource(target);
    expect(source).toMatchObject({
      width,
      height,
      intrinsicOversized: width !== 15_000,
      snapshot: true,
    });
    await release();
  }
  for (const [width, xml, kind] of [
    [NaN, "<svg/>", "malformed"],
    [10, "x".repeat(4 * 1024 * 1024 + 1), "resource_limit"],
  ] as const) {
    const target = {
      kind: "held" as const,
      ...heldSvgSnapshot("Mermaid", { xml, width, height: 10 }),
    };
    expect(
      mediaExternalOpenTarget(target, {
        beforeOpen: async () => {},
        onAttempt() {},
      }),
    ).toBeNull();
    await expect(loadMediaSource(target)).rejects.toMatchObject({ kind });
  }
});

test("media pauses before opening in any application, not before reveal", async () => {
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: new JSDOM("", { url: "http://localhost/" }).window,
  });
  const steps: string[] = [];
  mockNativeIpc((command, args) => {
    steps.push(`${command}:${JSON.stringify(args)}`);
    return null;
  });
  const target = mediaExternalOpenTarget(
    {
      path: "clips/Intro.MOV",
      projectPath: "/work/project",
      spaceId: null,
      spacePath: "/work/project",
    },
    {
      beforeOpen: async () => {
        steps.push("pause");
      },
      onAttempt: () => steps.push("attempt"),
    },
  );
  if (!target) throw new Error("Missing file action");
  const input =
    '"projectPath":"/work/project","spaceId":null,"targetPath":"clips/Intro.MOV"';

  expect(target.preferenceKey).toBe("file:mov");
  await target.open("org.videolan.vlc");
  await target.open(null);
  await target.reveal?.();

  expect(steps).toEqual([
    "attempt",
    "pause",
    `media_open_external:{${input},"appId":"org.videolan.vlc"}`,
    "attempt",
    "pause",
    `media_open_external:{${input},"appId":null}`,
    "attempt",
    `media_reveal_external:{${input}}`,
  ]);
  clearNativeMocks();
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: previousWindow,
  });
});

test("a file outside the Space loads and opens through its owner", async () => {
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: new JSDOM("", { url: "http://localhost/" }).window,
  });
  const steps: string[] = [];
  mockNativeIpc((command, args) => {
    steps.push(`${command}:${JSON.stringify(args)}`);
    if (command === "content_source_issue") {
      return {
        animated: false,
        capabilityToken: "token",
        family: "image",
        format: "png",
        generation: "g1",
        height: 1,
        inlinePreview: true,
        intrinsicOversized: false,
        mimeType: "image/png",
        requiresRangeRequests: false,
        sizeBytes: 4,
        width: 1,
      };
    }
    return null;
  });
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc(path: string, protocol: string): string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;
  const { checkMediaSource, loadMediaSource, subscribeMediaInvalidated } =
    await import("./media-api");
  const target = {
    createSource: () =>
      createAgentContextSkillMediaSource(
        "/work/project",
        "space-a",
        "skill:review",
        "assets/logo.png",
      ),
    externalOpen: {
      listApps: async () => [],
      open: async (appId: string | null) => {
        steps.push(`owner-open:${appId}`);
      },
      preferenceKey: "file:png",
      reveal: async () => {
        steps.push("owner-reveal");
      },
    },
    kind: "local" as const,
    path: "/home/user/.claude/skills/review/assets/logo.png",
  };

  const { source, release } = await loadMediaSource(target);
  await checkMediaSource(target, source);
  const unlisten = await subscribeMediaInvalidated(target, () => undefined);
  unlisten();
  const open = mediaExternalOpenTarget(target, {
    beforeOpen: async () => {
      steps.push("pause");
    },
    onAttempt: () => steps.push("attempt"),
  });
  if (!open) throw new Error("Missing local action");
  await open.open("preview");
  await open.reveal?.();

  expect(source.capabilityToken).toBe("token");
  expect(source.sourceUrl).toBe("svode-content://localhost/token");
  await release();
  expect(steps).toEqual([
    'content_source_issue:{"projectPath":"/work/project","spaceId":"space-a","targetPath":"assets/logo.png","kind":"skill_image","itemId":"skill:review"}',
    'content_source_validate:{"projectPath":"/work/project","capabilityToken":"token"}',
    "attempt",
    "pause",
    "owner-open:preview",
    "attempt",
    "owner-reveal",
    'content_source_revoke:{"projectPath":"/work/project","capabilityToken":"token"}',
  ]);
  clearNativeMocks();
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: previousWindow,
  });
});

test("ordinary and Skill playback use only the issued owner; prior peer refuses without fallback", async () => {
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: new JSDOM("", { url: "http://localhost/" }).window,
  });
  const calls: { operation: string; args: unknown }[] = [];
  let supported = true;
  mockNativeIpc((operation, args) => {
    calls.push({ operation, args });
    if (operation === "content_source_issue") {
      if (!supported)
        throw {
          class: "invalid_parameters",
          message: "unknown playback intent",
        };
      return {
        family: "audio",
        format: "wav",
        mimeType: "audio/wav",
        capabilityToken: "playback",
        generation: "g",
        sizeBytes: 80_000_000,
        width: null,
        height: null,
        animated: false,
        inlinePreview: true,
        intrinsicOversized: false,
        requiresRangeRequests: true,
      };
    }
    if (
      operation === "content_source_validate" ||
      operation === "content_source_revoke"
    )
      return null;
    throw new Error("unexpected native command " + operation);
  });
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        convertFileSrc(path: string, protocol: string): string;
      };
    }
  ).__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${path}`;
  try {
    const { loadMediaSource, checkMediaSource } = await import("./media-api");
    const projectPath = 'svode-remote:["host","copy"]';
    const target = {
      projectPath,
      spacePath: projectPath,
      spaceId: null,
      path: "clip.wav",
    };
    const ordinary = await loadMediaSource(target);
    expect(ordinary.source.sourceUrl).toBe(
      "svode-content://localhost/playback",
    );
    await checkMediaSource(target, ordinary.source);
    await ordinary.release();
    const skill = await createAgentContextSkillMediaSource(
      projectPath,
      null,
      "issued-skill",
      "clip.wav",
    );
    expect(skill.contentProjectPath).toBe(projectPath);
    const { withMediaSourceUrl, revokeMediaSource } =
      await import("@/platform/media/media-api");
    expect(withMediaSourceUrl(skill).sourceUrl).toBe(
      "svode-content://localhost/playback",
    );
    await revokeMediaSource(skill.capabilityToken, skill.contentProjectPath);
    supported = false;
    await expect(loadMediaSource(target)).rejects.toMatchObject({
      kind: "capability_unavailable",
    });
    expect(calls.map(({ operation }) => operation)).toEqual([
      "content_source_issue",
      "content_source_validate",
      "content_source_revoke",
      "content_source_issue",
      "content_source_revoke",
      "content_source_issue",
    ]);
    expect(calls[0]?.args).toEqual({
      projectPath,
      spaceId: null,
      targetPath: "clip.wav",
      kind: "playback",
    });
    expect(calls[3]?.args).toEqual({
      projectPath,
      spaceId: null,
      targetPath: "clip.wav",
      kind: "skill_playback",
      itemId: "issued-skill",
    });
  } finally {
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
  }
});
