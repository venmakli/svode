import * as bunTest from "bun:test";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { renderToStaticMarkup } from "react-dom/server";

import type { CollectionCreateCapability } from "@/features/collection";

// The module mocks must not reach other test files of the process.
const isolated = process.env.SVODE_ATTACHMENTS_CREATE_TEST === "1";
if (!isolated) {
  test("attachments create intents", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_ATTACHMENTS_CREATE_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 60_000);
}
const isolatedTest = (isolated ? test : () => undefined) as typeof test;

let importResult: () => Promise<unknown> = async () => ({});
let refreshResult: () => Promise<void> = async () => undefined;
let refreshed = 0;
let picked = 0;
let importedInputs: unknown[] = [];
let order: string[] = [];
let cancelImport: () => void = () => undefined;

if (isolated) {
  const { mock } = bunTest;
  mock.module("sonner", () => ({
    toast: {
      loading: (
        _text: string,
        options?: { cancel?: { onClick: () => void } },
      ) => {
        cancelImport = options?.cancel?.onClick ?? (() => undefined);
        return 1;
      },
      dismiss: () => undefined,
    },
  }));
  mock.module("../api/attachments-api", () => ({
    importAttachmentFile: (input: unknown) => {
      importedInputs.push(input);
      return importResult();
    },
    pickAttachmentImportSource: async () => {
      picked++;
      order.push("picker");
      return "/Users/me/photo.png";
    },
  }));
  mock.module("@/features/page/scope-surface", () => ({
    usePageSurfaceSession: () => ({
      runMutation: (operation: () => Promise<void>) => {
        order.push("flush");
        return operation();
      },
    }),
  }));
  mock.module("@/features/page", () => ({
    publishPageFilenameWarnings: () => undefined,
  }));
  mock.module("@/features/page/page-api", () => ({
    createPage: async () => ({ path: "Untitled.md", warnings: [] }),
  }));
  mock.module("@/features/page/navigation", () => ({
    useOpenPage: () => () => undefined,
  }));
  mock.module("@/features/space", () => ({
    useSpaceTreeSync: (
      select: (state: { reloadTreePathParent(): Promise<void> }) => unknown,
    ) => select({ reloadTreePathParent: async () => undefined }),
  }));
}

async function importIntent(
  projectPath = "/project",
  importUnavailableReason?: string,
) {
  const { useAttachmentsCreate } = await import("./use-attachments-create");
  let capability: CollectionCreateCapability | null = null;
  function Harness({
    onCapability,
  }: {
    onCapability(value: CollectionCreateCapability): void;
  }) {
    const value = useAttachmentsCreate({
      owner: {
        contentPath: "Plan/README.md",
        hasDirectCollection: false,
        identityKind: "page-directory",
        ownerKey: "plan",
        ownerPath: "Plan",
        projectPath,
        spaceId: "root",
        spacePath: projectPath,
      },
      readOnly: false,
      importUnavailableReason,
      refresh: async () => {
        refreshed += 1;
        await refreshResult();
      },
    });
    onCapability(value);
    return null;
  }
  renderToStaticMarkup(
    <Harness
      onCapability={(value) => {
        capability = value;
      }}
    />,
  );
  const intent = (
    capability as CollectionCreateCapability | null
  )?.intents.find((candidate) => candidate.id === "import-file");
  if (!intent) throw new Error("no import intent");
  return intent;
}

isolatedTest(
  "a refused import rejects with the text the create control shows",
  async () => {
    refreshed = 0;
    importResult = () =>
      Promise.reject({
        kind: "lfs_not_ready",
        reason: "s3_not_connected",
        code: "S3_NOT_CONNECTED",
        message:
          "Git LFS route is not ready: this device is not connected to the S3 storage of the project",
      });
    const intent = await importIntent();

    await expect(Promise.resolve(intent.run())).rejects.toThrow(
      "File not added: this device is not connected to the S3 storage of the project — choose S3 keys in Settings → Storage",
    );
    expect(refreshed).toBe(0);
  },
);

isolatedTest(
  "a refresh failure after the import is not reported as a file not added",
  async () => {
    refreshed = 0;
    importResult = async () => ({});
    refreshResult = () => Promise.reject(new Error("list failed"));
    const intent = await importIntent();

    await expect(Promise.resolve(intent.run())).rejects.toThrow("list failed");
    expect(refreshed).toBe(1);
    refreshResult = async () => undefined;
  },
);

isolatedTest(
  "remote import is disabled and never reads the local picker or file",
  async () => {
    importResult = async () => {
      throw new Error("should not import");
    };
    refreshed = 0;
    const intent = await importIntent(
      'svode-remote:["machine","project"]',
      "Unavailable in a remote project.",
    );
    expect(intent.getState()).toEqual({
      status: "disabled",
      reason: "Unavailable in a remote project.",
    });
    await intent.run();
    expect(refreshed).toBe(0);
  },
);

isolatedTest(
  "capable remote copy imports the originally captured owner",
  async () => {
    order = [];
    picked = 0;
    importedInputs = [];
    refreshed = 0;
    importResult = async () => ({ contentPath: "Plan/README.md" });
    refreshResult = async () => undefined;
    const project = 'svode-remote:["machine","project"]';
    const intent = await importIntent(project);
    expect(intent.getState()).toEqual({ status: "idle" });
    await intent.run();
    expect(order).toEqual(["flush", "picker"]);
    expect(picked).toBe(1);
    expect(importedInputs).toEqual([
      {
        projectPath: project,
        spaceId: null,
        contentPath: "Plan/README.md",
        sourcePath: "/Users/me/photo.png",
        copySession: undefined,
        signal: expect.any(AbortSignal),
      },
    ]);
    expect(refreshed).toBe(1);
  },
);

isolatedTest(
  "the receiving action cancels the original import but awaits its actual result",
  async () => {
    importedInputs = [];
    refreshed = 0;
    let resolveImport: (value: unknown) => void = () => undefined;
    let started: () => void = () => undefined;
    const admitted = new Promise<void>((resolve) => {
      started = resolve;
    });
    importResult = () =>
      new Promise((resolve) => {
        resolveImport = resolve;
        started();
      });
    refreshResult = async () => undefined;
    const intent = await importIntent();
    const pending = Promise.resolve(intent.run());
    await admitted;
    const input = importedInputs[0] as { signal: AbortSignal };
    expect(input.signal.aborted).toBe(false);
    cancelImport();
    expect(input.signal.aborted).toBe(true);
    // Already published receives success even if cancel was clicked.
    resolveImport({ contentPath: "Plan/README.md" });
    await pending;
    expect(refreshed).toBe(1);
  },
);
