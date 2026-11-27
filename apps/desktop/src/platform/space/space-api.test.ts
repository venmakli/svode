import { expect, test } from "bun:test";
import { JSDOM } from "jsdom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import type { CloneProgressDto } from "@/platform/git/git-types";
import { cloneMissingSpace, cloneProject, cloneSpace } from "./space-api";

test("each clone operation receives only the progress from its request", async () => {
  const dom = new JSDOM("", { url: "http://localhost/" });
  const previousWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: dom.window,
  });

  const calls: string[] = [];
  const channels: Array<{
    id: number;
    onmessage: (progress: CloneProgressDto) => void;
  }> = [];
  const cloned = { id: "cloned-project" };
  const finish = Promise.withResolvers<void>();
  mockNativeIpc(
    (command, args) => {
      expect(command).toBe("runtime_request");
      const { request, channel } = args as {
        request: { type: string; operation: string; params: unknown };
        channel: (typeof channels)[number];
      };
      expect(request.type).toBe("call");
      calls.push(request.operation);
      channels.push(channel);
      return finish.promise.then(() =>
        request.operation === "project_clone" ? cloned : null,
      );
    },
    { rawRuntimeRequests: true },
  );

  try {
    const received: Array<[string, number]> = [];
    const record = (label: string) => (progress: CloneProgressDto) => {
      received.push([label, progress.percent]);
    };
    const url = "https://example.com/repo.git";
    const root = cloneProject(url, "/new-project", record("root"));
    const missing = cloneMissingSpace("/project", "missing", record("missing"));
    const space = cloneSpace(
      {
        url,
        targetPath: "/project/space",
        projectPath: "/project",
        gitType: "independent",
      },
      record("space"),
    );

    expect(calls).toEqual([
      "project_clone",
      "clone_missing_space",
      "git_clone_space",
    ]);
    expect(new Set(channels.map(({ id }) => id)).size).toBe(3);
    channels[2]!.onmessage({
      spacePath: "/project/space",
      phase: "Receiving objects",
      percent: 35,
    });
    channels[0]!.onmessage({
      spacePath: "/new-project",
      phase: "Receiving objects",
      percent: 20,
    });
    channels[1]!.onmessage({
      spacePath: "/project/missing",
      phase: "Receiving objects",
      percent: 75,
    });
    finish.resolve();

    expect((await root).id).toBe(cloned.id);
    await Promise.all([missing, space]);
    expect(received).toEqual([
      ["space", 35],
      ["root", 20],
      ["missing", 75],
    ]);
  } finally {
    finish.resolve();
    clearNativeMocks();
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: previousWindow,
    });
    dom.window.close();
  }
});
