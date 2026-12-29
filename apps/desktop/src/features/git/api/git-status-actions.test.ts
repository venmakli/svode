import { expect, test } from "bun:test";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { setActiveCopySession } from "@/platform/runtime/copy-address";
import { createTestDom } from "@/shared/testing/dom";
import { useGitStore, type GitStatus } from "../model";
import {
  commitAllSpace,
  commitSaveScopeAndMaybeSync,
  runSync,
} from "./git-actions";
import { refreshGitOnWindowFocus } from "./git-focus-actions";
import { listenGitOperationOutcomes } from "./git-operation-events";
import {
  refreshGitRemoteStatus,
  refreshGitStatus,
  retainGitStatus,
} from "./git-status-actions";

function snapshot(repository: string, ...paths: string[]): GitStatus {
  return {
    repository,
    branch: "main",
    ahead: 0,
    behind: 0,
    hasStaged: paths.length > 0,
    hasUnstaged: false,
    hasConflicts: false,
    tracking: null,
    files: paths.map((path) => ({ path, state: "modified" })),
    totalFiles: paths.length,
    omittedFiles: 0,
  };
}

const state = useGitStore.getState;
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

async function setup(project: string) {
  const dom = await createTestDom();
  let deliver!: (signal: unknown) => void;
  const interests: string[] = [];
  const calls: string[] = [];
  const reads: string[] = [];
  const answers = new Map<string, GitStatus | Promise<GitStatus>>();
  const commands = new Map<string, Promise<GitStatus>>();
  const subscriptions: Promise<void>[] = [];
  const releases = new Set<() => void>();
  const spaces = new Set<string>();
  mockNativeIpc(
    (command, args) => {
      if (command !== "runtime_request") throw new Error(command);
      const { request, channel } = args as {
        request: {
          type: string;
          operation: string;
          scope: { space?: string };
          enabled: boolean;
          params: { spacePath: string; remoteCounts?: boolean };
        };
        channel: { onmessage: (signal: unknown) => void };
      };
      if (request.type === "connect_signals") {
        deliver = channel.onmessage;
        return 1;
      }
      if (request.type === "set_signal_interest") {
        if (request.scope.space) {
          interests.push((request.enabled ? "+" : "-") + request.scope.space);
          if (request.enabled) return subscriptions.shift() ?? null;
        }
        return null;
      }
      calls.push(request.operation);
      if (request.operation !== "git_status")
        return commands.get(request.operation) ?? null;
      const { spacePath, remoteCounts } = request.params;
      if (remoteCounts !== false) calls.push("unexpected remote counters");
      reads.push(spacePath);
      return answers.get(spacePath) ?? snapshot(spacePath);
    },
    { rawRuntimeRequests: true },
  );
  const signal = (name: string, payload: unknown) => deliver({ name, payload });
  return {
    interests,
    calls,
    reads,
    answers,
    commands,
    subscriptions,
    signal,
    refresh: (spaces: string[] = [], projectPath = project) =>
      signal("runtime:refresh", { projectPath, spaces }),
    phase: (phase: string) =>
      signal("runtime:connection", { projectPath: project, status: { phase } }),
    watch(path = project, owner = project) {
      spaces.add(path);
      const release = retainGitStatus(project, path, owner);
      releases.add(release);
      return () => {
        if (releases.delete(release)) release();
      };
    },
    async dispose() {
      for (const release of releases) release();
      await settle();
      for (const path of spaces) state().clear(path);
      clearNativeMocks();
      await dom.dispose();
    },
  };
}

test("refresh reconciles only observed addresses of this copy, even without remote, phase or file events", async () => {
  const root = "/df425";
  const inline = root + "/inline";
  const neighbor = root + "/Neighbor";
  const submodule = root + "/linked";
  const f = await setup(root);
  try {
    f.answers.set(root, snapshot(root, "Diary.md"));
    for (const path of [root, inline, neighbor, submodule]) f.watch(path);
    f.watch(root);
    await settle();
    expect(f.reads).toEqual([root, inline, neighbor, submodule]);
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
    f.reads.length = 0;
    f.refresh([neighbor, root], "/foreign");
    await settle();
    expect(f.reads).toEqual([]);

    f.answers.set(root, snapshot(root));
    f.refresh();
    expect(state().statusPending[root]).toBe(true);
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
    await settle();
    expect(f.reads).toEqual([root]);
    expect(state().statuses[root].files).toEqual([]);
    expect(state().statusPending[root]).toBeUndefined();

    f.answers.set(root, snapshot(root, "Diary.md", "inline/Page.md", "linked"));
    f.answers.set(inline, snapshot(root, "Page.md"));
    f.answers.set(submodule, snapshot(submodule, "Child.md"));
    f.answers.set(neighbor, snapshot(neighbor, "Diary.md"));
    f.refresh([inline, submodule, root + "/hidden"]);
    await settle();
    expect(f.reads).toEqual([root, root, inline, submodule]);
    expect(state().statuses[root]).toEqual(await f.answers.get(root)!);
    expect(state().statuses[inline]).toEqual(await f.answers.get(inline)!);
    expect(state().statuses[neighbor].files).toEqual([]);
    expect(state().statuses[submodule]).toEqual(
      await f.answers.get(submodule)!,
    );
    f.refresh([neighbor]);
    await settle();
    expect(state().statuses[neighbor]).toEqual(await f.answers.get(neighbor)!);
    expect(f.calls).toEqual(Array(10).fill("git_status"));
  } finally {
    await f.dispose();
  }
});

test("a failed pre-commit read does not commit paths from the previous status", async () => {
  const root = "/df425-preflight";
  const f = await setup(root);
  const status = Promise.withResolvers<GitStatus>();
  const scope = { kind: "space", path: "", label: "space" } as const;
  try {
    f.answers.set(root, snapshot(root, "Diary.md"));
    f.watch();
    await settle();
    f.answers.set(root, status.promise);
    const save = commitSaveScopeAndMaybeSync(root, scope, []);
    status.reject(new Error("offline"));
    expect(await save).toBeNull();
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
    expect(state().statusErrors[root]?.kind).toBe("unavailable");
    expect(f.calls).toEqual(["git_status", "git_status"]);

    // Even an explicit write must not become a commit in a different copy.
    const delayed = Promise.withResolvers<GitStatus>();
    f.answers.set(root, delayed.promise);
    const pending = commitSaveScopeAndMaybeSync(root, scope, ["draft.md"]);
    state().invalidateStatus(root, "refresh", "other copy");
    state().applyStatus(root, snapshot(root, "different.md"));
    delayed.resolve(snapshot(root, "draft.md"));
    expect(await pending).toBeNull();
    expect(state().statuses[root].files[0].path).toBe("different.md");
    expect(f.calls).toEqual(["git_status", "git_status", "git_status"]);
  } finally {
    await f.dispose();
  }
});

test("a superseded pre-commit read never consumes the list still shown before the next read", async () => {
  const root = "/df425-changed";
  const scope = { kind: "space", path: "", label: "space" } as const;
  for (const signal of ["space:dirty", "git:committed"]) {
    const f = await setup(root);
    const stale = Promise.withResolvers<GitStatus>();
    const fresh = Promise.withResolvers<GitStatus>();
    try {
      f.answers.set(root, snapshot(root, "A.md"));
      f.watch();
      await settle();
      f.answers.set(root, stale.promise);
      const save = commitSaveScopeAndMaybeSync(root, scope, []);
      f.answers.set(root, fresh.promise);
      f.signal(signal, { space: root, spacePath: root, repoPath: root });
      stale.resolve(snapshot(root, "B.md"));
      expect(await save).toBeNull();
      expect(state().statuses[root].files[0].path).toBe("A.md");
      fresh.resolve(snapshot(root, "C.md"));
      await refreshGitStatus(root);
      expect(state().statuses[root].files[0].path).toBe("C.md");
      expect(f.calls.every((call) => call === "git_status")).toBe(true);
    } finally {
      stale.resolve(snapshot(root));
      fresh.resolve(snapshot(root));
      await f.dispose();
    }
  }
});

test("Windows drive forms match and a refresh during subscription waits for confirmation", async () => {
  const root = "C:/Project";
  const space = root + "/Pages";
  const f = await setup(root);
  const ack = Promise.withResolvers<void>();
  try {
    f.subscriptions.push(ack.promise);
    f.watch(space);
    const leave = f.watch(space);
    await settle();
    f.refresh([String.raw`\\?\C:\Project\Pages`], String.raw`\\?\C:\Project`);
    leave();
    await settle();
    expect(f.interests).toEqual(["+" + space]);
    expect(f.reads).toEqual([]);
    ack.resolve();
    await settle();
    expect(f.reads).toEqual([space]);
    f.refresh([String.raw`\\?\C:\Project\Pages`], String.raw`\\?\C:\Project`);
    await settle();
    expect(f.reads).toEqual([space, space]);
  } finally {
    ack.resolve();
    await f.dispose();
  }
  expect(f.interests).toEqual(["+" + space, "-" + space]);
});

test("a refused interest never confirms files and recovers after reconnect or explicit retry", async () => {
  const root = "/df425-subscription";
  const f = await setup(root);
  const ack = Promise.withResolvers<void>();
  try {
    f.subscriptions.push(ack.promise);
    f.watch();
    await settle();
    f.phase("reconnecting");
    ack.reject(new Error("unavailable"));
    await settle();
    expect(state().statusErrors[root]?.kind).toBe("unavailable");
    expect(f.reads).toEqual([]);
    f.phase("connected");
    await settle();
    expect(f.reads).toEqual([root]);
    f.phase("disconnected");
    expect(state().statusErrors[root]?.kind).toBe("unavailable");
    await refreshGitStatus(root);
    expect(f.reads).toEqual([root, root]);
    expect(state().statusErrors[root]).toBeUndefined();
  } finally {
    ack.resolve();
    await f.dispose();
  }
});

test("refresh, dirty and commit invalidate both success and failure immediately, sharing one follow-up", async () => {
  const root = "/df425-race";
  const f = await setup(root);
  try {
    f.watch();
    f.watch();
    await settle();
    const previous = state().statuses[root];
    for (const fail of [true, false]) {
      const current = Promise.withResolvers<GitStatus>();
      const next = Promise.withResolvers<GitStatus>();
      f.answers.set(root, current.promise);
      f.reads.length = 0;
      f.refresh();
      await settle();
      f.answers.set(root, next.promise);
      for (let i = 0; i < 10; i++) f.refresh();
      f.signal("space:dirty", { space: root });
      f.signal("git:committed", { spacePath: root, repoPath: root });
      await settle();
      expect(f.reads).toEqual([root]);
      if (fail) current.reject(new Error("old error"));
      else current.resolve(snapshot(root, "stale.md"));
      await settle();
      expect(f.reads).toEqual([root, root]);
      expect(state().statuses[root]).toBe(previous);
      expect(state().statusErrors[root]).toBeUndefined();
      expect(state().statusPending[root]).toBe(true);
      next.reject(new Error("new error"));
      await settle();
      expect(state().statusErrors[root]?.kind).toBe("unavailable");
      expect(state().statusPending[root]).toBeUndefined();
      expect(f.reads).toEqual([root, root]);
    }
    const last = Promise.withResolvers<GitStatus>();
    f.answers.set(root, last.promise);
    f.refresh();
    await settle();
    f.answers.set(root, snapshot(root, "Diary.md"));
    f.signal("space:dirty", { space: root });
    last.resolve(snapshot(root, "obsolete.md"));
    await settle();
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
  } finally {
    await f.dispose();
  }
});

test("the last consumer cancels a queued read and admitting a different copy at the same path forgets the old snapshot", async () => {
  const root = "/df425-detach";
  const f = await setup(root);
  try {
    const leave = f.watch();
    await settle();
    const held = Promise.withResolvers<GitStatus>();
    f.answers.set(root, held.promise);
    f.refresh();
    await settle();
    f.refresh();
    leave();
    held.resolve(snapshot(root, "late.md"));
    await settle();
    expect(f.reads).toEqual([root, root]);
    expect(f.interests).toEqual(["+" + root, "-" + root]);
    expect(state().statuses[root].files).toEqual([]);

    const old = Promise.withResolvers<GitStatus>();
    f.answers.set(root, old.promise);
    f.watch();
    await settle();
    setActiveCopySession(7);
    f.watch(root, "other-copy");
    expect(state().statuses[root]).toBeUndefined();
    f.answers.set(root, snapshot(root, "Diary.md"));
    old.resolve(snapshot(root, "late.md"));
    await settle();
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
    f.phase("reconnecting");
    expect(state().statusErrors[root]?.kind).toBe("unavailable");
    f.phase("restarted");
    f.answers.set(root, snapshot(root));
    f.refresh();
    await settle();
    expect(state().statuses[root].files).toEqual([]);
  } finally {
    await f.dispose();
  }
});

test("old save, focus, counters and sync results cannot clear a newer status failure", async () => {
  const root = "/df425-commands";
  const f = await setup(root);
  const operations = listenGitOperationOutcomes(root, () => {});
  try {
    await operations.ready;
    f.watch();
    await settle();
    const previous = state().statuses[root];
    const held = Promise.withResolvers<GitStatus>();
    for (const command of [
      "git_commit_all",
      "git_sync_trigger",
      "git_fetch_status",
    ])
      f.commands.set(command, held.promise);
    const pending = [
      commitAllSpace(root),
      refreshGitOnWindowFocus(root),
      refreshGitRemoteStatus(root),
      runSync(root, async () => ({
        type: "success",
        remoteStatus: await held.promise,
      })),
    ];
    const event = { projectPath: root, repository: root, error: null };
    f.signal("git:sync-state", { ...event, active: true, report: null });
    await settle();
    const current = Promise.withResolvers<GitStatus>();
    f.answers.set(root, current.promise);
    f.refresh();
    await settle();
    current.reject(new Error("new error"));
    await settle();
    const failure = state().statusErrors[root];
    expect(failure.kind).toBe("unavailable");
    const stale = snapshot(root, "obsolete.md");
    held.resolve(stale);
    await Promise.all(pending);
    f.signal("git:sync-state", {
      ...event,
      active: false,
      report: { type: "success", remoteStatus: stale },
    });
    expect(state().statusErrors[root]).toBe(failure);
    expect(state().statuses[root]).toBe(previous);
    expect(state().backendSyncing[root]).toBe(false);
    expect(state().remoteStatuses[root]).toBeUndefined();
    expect(f.reads).toEqual([root, root]);
    f.answers.set(root, snapshot(root, "Diary.md"));
    await refreshGitStatus(root);
    expect(state().statusErrors[root]).toBeUndefined();
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
    f.signal("git:sync-state", {
      ...event,
      active: false,
      report: { type: "success", remoteStatus: { ...stale, ahead: 3 } },
    });
    expect(state().remoteStatuses[root].ahead).toBe(3);
    expect(state().statuses[root].files[0].path).toBe("Diary.md");
  } finally {
    operations.release();
    await f.dispose();
  }
});
