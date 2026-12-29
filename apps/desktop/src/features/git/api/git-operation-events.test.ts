import { expect, test } from "bun:test";
import {
  clearNativeMocks,
  emitNativeTestEvent,
  mockNativeIpc,
} from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import { useGitStore, useSpacesPublicationStore } from "../model";
import {
  commitAllSpace,
  commitFileAndMaybeSync,
  commitPathsAndMaybeSync,
  syncSpace,
} from "./git-actions";
import { listenGitOperationOutcomes } from "./git-operation-events";
import { publishBlockedSpaces } from "./git-spaces-publication-actions";
import { retainGitStatus } from "./git-status-actions";
import { abortGitSyncMerge, refreshGitSyncStop } from "./git-sync-stop-actions";

const state = useGitStore.getState;
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

function status(repository: string, ahead: number) {
  return {
    repository,
    branch: "main",
    ahead,
    behind: 0,
    hasStaged: false,
    hasUnstaged: false,
    hasConflicts: false,
    tracking: "origin/main",
    files: [],
    totalFiles: 0,
    omittedFiles: 0,
  };
}

async function setup(
  path: string,
  replies: Record<string, Promise<unknown>> = {},
) {
  const dom = await createTestDom();
  const calls: string[] = [];
  mockNativeIpc(
    (command) => {
      calls.push(command);
      if (command === "git_status") return status(path, 0);
      if (command in replies) return replies[command];
      throw new Error(command);
    },
    { shouldMockEvents: true },
  );
  const listener = listenGitOperationOutcomes(path, () => {});
  await listener.ready;
  const release = retainGitStatus(path, path, path);
  await settle();
  return {
    calls,
    sync: (ahead?: number, background = false) =>
      emitNativeTestEvent("git:sync-state", {
        projectPath: path,
        repository: path,
        active: ahead === undefined,
        background,
        report:
          ahead === undefined
            ? null
            : { type: "success", remoteStatus: status(path, ahead) },
        error: null,
      }),
    async refresh() {
      await emitNativeTestEvent("runtime:refresh", {
        projectPath: path,
        spaces: [],
      });
      await settle();
    },
    async dispose() {
      release();
      listener.release();
      state().clear(path);
      useSpacesPublicationStore.getState().setRun(path, null);
      await settle();
      clearNativeMocks();
      await dom.dispose();
    },
  };
}

for (const failure of [false, true]) {
  test(`late save ${failure ? "error" : "success"} reaches its caller without changing the new channel`, async () => {
    const path = "/df425-project/child";
    const result = Promise.withResolvers<unknown>();
    const f = await setup(path, {
      git_commit_file: result.promise,
      git_commit_all: result.promise,
      git_commit_paths: result.promise,
      git_sync_trigger: Promise.resolve(null),
    });
    try {
      state().applyStatus(path, {
        ...status(path, 0),
        hasStaged: true,
        totalFiles: 1,
        files: [{ path: "Diary.md", state: "modified" }],
      });
      const saves = [
        commitFileAndMaybeSync(path, "Diary.md"),
        commitAllSpace(path),
        commitPathsAndMaybeSync(path, ["Diary.md"]),
      ];
      await f.refresh();
      state().setPublication(path, {
        childHead: "new",
        child: "published",
        parent: {
          repository: "/df425-project",
          pointer: "pending",
          error: { kind: "repository_access_denied" },
        },
      });
      state().setBranchError(path, "new branch error");
      const publication = state().publications[path];
      const rejected = { kind: "git_branch_blocked", reason: "missing_branch" };
      if (failure) result.reject(rejected);
      else result.resolve(status(path, 9));
      for (const response of await Promise.allSettled(saves)) {
        if (failure)
          expect(response).toEqual({ status: "rejected", reason: rejected });
        else
          expect(response).toEqual({
            status: "fulfilled",
            value: { status: status(path, 9), committedPaths: ["Diary.md"] },
          });
      }
      expect(state().publications[path]).toBe(publication);
      expect(state().branchError[path]).toBe("new branch error");
      expect(state().statuses[path].ahead).toBe(0);
      expect(f.calls).not.toContain("git_sync_trigger");
      expect(f.calls.filter((call) => call === "git_status")).toHaveLength(2);
    } finally {
      await f.dispose();
    }
  });
}

test("a missed sync completion neither swallows future outcomes nor keeps the repository busy", async () => {
  const path = "/df425-missed-completion";
  const f = await setup(path);
  try {
    await f.sync();
    await f.sync(undefined, true);
    await f.refresh();
    // Two overlapping operations after the gap. Only their own completions
    // can keep the indicator active, regardless of earlier missed signals.
    await f.sync();
    await f.sync();
    await f.sync(1);
    expect(state().backendSyncing[path]).toBe(true);
    expect(state().statuses[path].ahead).toBe(1);
    await f.sync(2);
    expect(state().backendSyncing[path]).toBe(false);
    expect(state().statuses[path].ahead).toBe(2);
    await f.sync(undefined, true);
    expect(state().backendSyncing[path]).toBe(false);
    await f.sync(3, true);
    expect(state().remoteStatuses[path].ahead).toBe(3);
    expect(state().statuses[path].ahead).toBe(3);
  } finally {
    await f.dispose();
  }
});

for (const failure of [false, true]) {
  test(`late sync ${failure ? "error" : "success"} preserves a newer conflict and publication block`, async () => {
    const path = "/df425-sync-race";
    const sync = Promise.withResolvers<unknown>();
    const publish = Promise.withResolvers<unknown>();
    const abort = Promise.withResolvers<unknown>();
    const preflight = Promise.withResolvers<unknown>();
    const f = await setup(path, {
      git_sync: sync.promise,
      git_publish_spaces: publish.promise,
      git_merge_abort: abort.promise,
      git_sync_preflight: preflight.promise,
    });
    try {
      await f.sync();
      const request = syncSpace(path);
      const publication = publishBlockedSpaces(
        { project: path, spaces: [] },
        [],
      );
      const aborted = abortGitSyncMerge(path);
      const checking = refreshGitSyncStop(path);
      await settle();
      expect(f.calls).toContain("git_publish_spaces");
      await f.refresh();
      state().setSyncStop(path, {
        kind: "conflict",
        files: ["Diary.md"],
        kinds: [],
        service: [],
      });
      state().setPublicationBlock(path, {
        project: path,
        spaces: [{ path: "Neighbor", class: "local_commits" }],
      });
      const stop = state().syncStop[path];
      const block = state().publicationBlock[path];
      const unchanged = () => {
        expect(state().syncStop[path]).toBe(stop);
        expect(state().publicationBlock[path]).toBe(block);
        expect(state().statuses[path].ahead).toBe(0);
      };
      await f.sync(9);
      unchanged();
      const success = { type: "success", remoteStatus: status(path, 9) };
      if (failure) sync.reject("sync failed");
      else sync.resolve(success);
      expect((await request).type).toBe(failure ? "Failed" : "Success");
      unchanged();
      if (failure) publish.reject("publication failed");
      else publish.resolve({ spaces: [], project: success });
      await publication;
      unchanged();
      abort.resolve(status(path, 9));
      await aborted;
      unchanged();
      preflight.resolve(null);
      await checking;
      unchanged();
    } finally {
      await f.dispose();
    }
  });
}

test("an unknown sync still reads the owner's unfinished operation after a gap", async () => {
  const path = "/df425-unknown-sync";
  const sync = Promise.withResolvers<unknown>();
  const f = await setup(path, {
    git_sync: sync.promise,
    git_sync_preflight: Promise.resolve({
      type: "unmergedFiles",
      files: ["Diary.md"],
    }),
    git_publication_status: Promise.resolve(null),
  });
  try {
    const request = syncSpace(path);
    await f.refresh();
    sync.reject({ class: "operation_outcome_unknown" });
    expect((await request).type).toBe("Unknown");
    expect(state().syncStop[path]).toEqual({
      kind: "unmerged",
      files: ["Diary.md"],
      kinds: [],
    });
    expect(f.calls.filter((call) => call === "git_sync")).toHaveLength(1);
    expect(f.calls).toContain("git_publication_status");
  } finally {
    await f.dispose();
  }
});
