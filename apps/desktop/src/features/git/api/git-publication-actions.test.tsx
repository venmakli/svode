import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { renderToStaticMarkup } from "react-dom/server";
import { JSDOM } from "jsdom";
import { mockNativeIpc, clearNativeMocks } from "@/platform/native/testing";
import { getLocale, setLocale } from "@/paraglide/runtime.js";
import * as m from "@/paraglide/messages.js";
import { useGitStore } from "../model/git-store";
import { parentRecoveryAction, isFullSyncSuccess } from "../model/publication";
import { GitPublicationResult } from "../ui/git-publication-result";
import { publicationCopy } from "../ui/git-publication-copy";
import {
  recordSyncPublication,
  refreshGitPublication,
  retryParentPublication,
} from "./git-publication-actions";
import {
  commitFileAndMaybeSync,
  commitAllSpace,
  commitPathsAndMaybeSync,
  continueGitResolve,
  syncSpace,
} from "./git-actions";
import { refreshGitRemoteStatus } from "./git-status-actions";
import { gitSyncErrorMessage } from "./git-sync-error";
import { toParentPublication } from "./git-mappers";
import type { GitPublicationStatus, ParentPublication } from "../model/types";

if (process.env.SVODE_PUBLICATION_TEST !== "1") {
  test("publication state, recovery and localized surface scenarios", () => {
    const result = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_PUBLICATION_TEST: "1" },
        encoding: "utf8",
      },
    );
    if (result.status !== 0) throw new Error(result.stdout + result.stderr);
    expect(result.status).toBe(0);
  });
} else {
  const dom = new JSDOM("<!doctype html>");
  Object.defineProperty(globalThis, "window", {
    value: dom.window,
    configurable: true,
  });
  const path = "/project/child";
  const publication: GitPublicationStatus = {
    childHead: "sha",
    child: "published",
    parent: { repository: "/project", pointer: "pending", target: "target" },
  };
  const status = {
    branch: "main",
    ahead: 0,
    behind: 0,
    hasStaged: false,
    hasUnstaged: false,
    hasConflicts: false,
    tracking: "origin/main",
    files: [],
  };

  test("the Spaces that stop publication survive successful and failed counter refreshes", async () => {
    let failFetch = false;
    let fetches = 0;
    const spaces = [{ path: "develop", class: "local_commits" as const }];
    mockNativeIpc(async (command) => {
      if (command === "git_sync")
        throw {
          kind: "git_publication_blocked",
          repository: "/project",
          reason: "spaces",
          spaces,
        };
      if (command === "git_fetch_status") {
        fetches++;
        if (failFetch) throw "git fetch failed: connection timed out";
        return status;
      }
      throw new Error(command);
    });
    try {
      const outcome = await syncSpace(path);
      const cause = { project: "/project", spaces };
      expect(outcome.type === "Failed" && outcome.block).toEqual(cause);
      // A stop by Spaces is not a sync error.
      expect(useGitStore.getState().syncError[path] === undefined).toBe(true);
      expect(useGitStore.getState().publicationBlock[path]).toEqual(cause);
      await Promise.all([
        refreshGitRemoteStatus(path),
        refreshGitRemoteStatus(path),
      ]);
      expect(fetches).toBe(2);
      expect(useGitStore.getState().publicationBlock[path]).toEqual(cause);
      failFetch = true;
      await refreshGitRemoteStatus(path).catch(() => {});
      expect(useGitStore.getState().publicationBlock[path]).toEqual(cause);
      expect(
        useGitStore
          .getState()
          .remoteError[path].includes("connection timed out"),
      ).toBe(true);
      failFetch = false;
      await refreshGitRemoteStatus(path);
      expect(useGitStore.getState().remoteError[path] === undefined).toBe(true);
      expect(useGitStore.getState().publicationBlock[path]).toEqual(cause);
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("repeat triggers, explicit intent and a saved generation all reach the backend owner", async () => {
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const backgrounds: unknown[] = [];
    const triggers: unknown[] = [];
    mockNativeIpc(async (command, args) => {
      if (command === "git_sync_trigger") {
        triggers.push((args as { trigger: string }).trigger);
        return null;
      }
      if (command === "git_sync") {
        backgrounds.push((args as { background: boolean }).background);
        await pending;
        return {
          type: "success",
          publishedHead: "latest",
          remoteStatus: status,
        };
      }
      if (command === "git_status" || command === "git_commit_file")
        return status;
      if (command === "git_get_user_policy") return { autoSync: true };
      throw new Error(command);
    });
    try {
      const first = syncSpace(path, true);
      const repeated = syncSpace(path, true);
      const explicit = syncSpace(path, false);
      await commitFileAndMaybeSync(path, "README.md");
      // The sync after a commit belongs to the rhythm of the repository.
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(backgrounds).toEqual([true, true, false]);
      expect(triggers).toEqual(["committed"]);
      // Only the explicit sync shows that it runs.
      expect(useGitStore.getState().syncing[path]).toBe(true);
      release();
      await explicit;
      expect(useGitStore.getState().syncing[path] === undefined).toBe(true);
      await Promise.all([first, repeated]);
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(backgrounds.length).toBe(3);
      expect(useGitStore.getState().syncing[path] === undefined).toBe(true);
      expect(useGitStore.getState().remoteChecked[path]).toBe(true);
    } finally {
      release();
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("root-open is admitted while child runs; backend resolves relationship and coverage", async () => {
    for (const rootPath of ["/project", "C:\\project"]) {
      const childPath = `${rootPath}${rootPath.includes("\\") ? "\\" : "/"}child`;
      let release!: () => void;
      let started!: () => void;
      const entered = new Promise<void>((resolve) => {
        started = resolve;
      });
      const pending = new Promise<void>((resolve) => {
        release = resolve;
      });
      const calls: string[] = [];
      mockNativeIpc(async (command, args) => {
        if (command === "git_get_user_policy") return { autoSync: true };
        if (command === "git_status") return status;
        if (command === "git_sync") {
          const target = String((args as { spacePath: string }).spacePath);
          calls.push(target);
          if (target === childPath) {
            started();
            await pending;
          }
          return {
            type: "success",
            publishedHead: "published",
            remoteStatus: status,
          };
        }
        throw new Error(command);
      });
      try {
        const child = syncSpace(childPath, true);
        await entered;
        const parent = syncSpace(rootPath, true);
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(calls).toEqual([childPath, rootPath]);
        release();
        await Promise.all([child, parent]);
        expect(calls).toEqual([childPath, rootPath]);
      } finally {
        release();
        clearNativeMocks();
        useGitStore.getState().clear(childPath);
        useGitStore.getState().clear(rootPath);
      }
    }
  });

  test("publication reasons and parent Git stderr remain readable in both locales", async () => {
    const locale = getLocale();
    try {
      for (const language of ["en", "ru"] as const) {
        await setLocale(language, { reload: false });
        const reasons = new Set<string>();
        for (const reason of [
          "configuration",
          "source_unavailable",
          "revision_unavailable",
          "target_changed",
        ]) {
          const copy = gitSyncErrorMessage({
            kind: "git_publication_blocked",
            reason,
            stderr: "SECRET",
          });
          expect(copy.includes("SECRET")).toBe(false);
          reasons.add(copy);
        }
        expect(reasons.size).toBe(4);
        const classes = new Set<string>();
        for (const spaceClass of [
          "local_commits",
          "outside_branch",
          "missing",
          "unverified",
          "source_unavailable",
          "uninitialized",
          "configuration",
        ]) {
          const copy = gitSyncErrorMessage({
            kind: "git_publication_blocked",
            repository: "/project",
            reason: "spaces",
            spaces: [{ path: "develop", class: spaceClass }],
            stderr: "SECRET",
          });
          expect(copy.includes("SECRET")).toBe(false);
          classes.add(copy);
        }
        // Text without the list only names the stop by its classes; the list
        // is the block's.
        expect([...classes]).toEqual([
          m.git_sync_publication_blocked_status(),
          m.git_sync_publication_verify_failed_status(),
        ]);
        const parent = toParentPublication({
          repository: "/project",
          pointer: "local",
          error:
            "git push failed: https://user:SECRET@example.test/repo rejected by hook",
        });
        const copy = publicationCopy({ ...publication, parent });
        expect(copy.reason?.includes("rejected by hook")).toBe(true);
        expect(copy.reason?.includes("SECRET")).toBe(false);
      }
    } finally {
      await setLocale(locale, { reload: false });
    }
  });

  test("file/all/paths save succeeds with denied parent and does not claim publication", async () => {
    const calls: string[] = [];
    mockNativeIpc((command) => {
      calls.push(command);
      if (command === "git_get_user_policy") return { autoSync: false };
      if (command === "git_sync_trigger") return null;
      if (command.startsWith("git_commit_"))
        return {
          ...status,
          parent: {
            ...publication.parent,
            error: { kind: "repository_access_denied", status: "read_only" },
          },
        };
      throw new Error(command);
    });
    try {
      for (const run of [
        () => commitFileAndMaybeSync(path, "note", "/project"),
        () => commitAllSpace(path, "/project"),
        () => commitPathsAndMaybeSync(path, ["note"], "/project"),
      ]) {
        await run();
        const value = useGitStore.getState().publications[path]!;
        expect(value.child).toBe("local");
        expect(value.parent.error?.status).toBe("read_only");
        expect(parentRecoveryAction(value)).toBe("sync");
      }
      expect(
        calls.some((c) => c === "git_sync" || c === "repository_access_verify"),
      ).toBe(false);
      // Every manual commit is an action of the rhythm, whatever the commit
      // toggles; the backend applies the sync toggle.
      expect(calls.filter((c) => c === "git_sync_trigger").length).toBe(3);
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("parent-only retry sends current target without child save or push", async () => {
    useGitStore.getState().setPublication(path, publication);
    mockNativeIpc((command, args) => {
      expect(command).toBe("git_retry_parent");
      expect(args).toEqual({
        spacePath: path,
        expectedHead: "sha",
        expectedParent: "/project",
        expectedTarget: "target",
      });
      return {
        ...publication,
        parent: { ...publication.parent, pointer: "published" },
      };
    });
    try {
      await retryParentPublication(path);
      expect(useGitStore.getState().publications[path]?.parent.pointer).toBe(
        "published",
      );
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("late inspection cannot erase a newer outcome or affect another Space", async () => {
    let finish!: (result: unknown) => void;
    mockNativeIpc(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    try {
      const pending = refreshGitPublication(path);
      await Promise.resolve();
      recordSyncPublication(path, {
        type: "Success",
        publishedHead: "new-sha",
        parent: publication.parent,
      });
      finish({ ...publication, childHead: "old-sha" });
      await pending;
      expect(useGitStore.getState().publications[path]?.childHead).toBe(
        "new-sha",
      );
      expect(useGitStore.getState().publications["/other"] === undefined).toBe(
        true,
      );
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("on-open and conflict continuation retain typed parent failures", async () => {
    mockNativeIpc((command) => {
      if (command === "git_get_user_policy") return { autoSync: true };
      if (command === "git_status") return status;
      if (command === "git_sync" || command === "git_resolve_continue")
        return {
          type: "success",
          publishedHead: "sha",
          remoteStatus: status,
          parent: {
            ...publication.parent,
            result: { type: "conflict", files: ["README.md"] },
          },
        };
      throw new Error(command);
    });
    try {
      await syncSpace(path, true);
      expect(
        useGitStore.getState().publications[path]?.parent.result?.type,
      ).toBe("Conflict");
      useGitStore.getState().clear(path);
      await continueGitResolve(path, ["README.md"]);
      expect(
        useGitStore.getState().publications[path]?.parent.result?.type,
      ).toBe("Conflict");
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });

  test("full/partial/access/auth/conflict actions and RU/EN surface", async () => {
    const original = getLocale();
    try {
      expect(
        isFullSyncSuccess({ type: "Success", parent: publication.parent }),
      ).toBe(false);
      expect(
        isFullSyncSuccess({
          type: "Success",
          parent: { ...publication.parent, pointer: "published" },
        }),
      ).toBe(true);
      expect(isFullSyncSuccess({ type: "Failed", message: "error" })).toBe(
        false,
      );
      const cases: [ParentPublication, string][] = [
        [
          {
            ...publication.parent,
            error: { kind: "repository_access_denied", status: "read_only" },
          },
          "none",
        ],
        [
          {
            ...publication.parent,
            error: { kind: "repository_access_denied", status: "unknown" },
          },
          "verify",
        ],
        [
          {
            ...publication.parent,
            result: { type: "AuthRequired", challenge: null },
          },
          "authenticate",
        ],
        [
          {
            ...publication.parent,
            result: { type: "Conflict", files: ["note"], kinds: [] },
          },
          "resolve",
        ],
        [{ ...publication.parent, policySkipped: true }, "retry"],
      ];
      for (const locale of ["en", "ru"] as const) {
        await setLocale(locale, { reload: false });
        for (const [parent, action] of cases) {
          const value = { ...publication, parent };
          expect(parentRecoveryAction(value)).toBe(action);
          const html = renderToStaticMarkup(
            <GitPublicationResult publication={value} error={null} />,
          );
          const copy = publicationCopy(value);
          expect(html.includes(copy.summary)).toBe(true);
          expect(html.includes(copy.child)).toBe(true);
          expect(html.includes("/project")).toBe(true);
          expect(copy.reason !== null).toBe(true);
          expect(
            publicationCopy({ ...value, child: "local" }).summary !==
              copy.summary,
          ).toBe(true);
        }
      }
    } finally {
      await setLocale(original, { reload: false });
    }
  });
}

if (process.env.SVODE_PUBLICATION_TEST === "1") {
  test("background operation events reach inline aliases and readers preserve their failure", async () => {
    const { recordGitOperationOutcome } =
      await import("./git-operation-events");
    const { selectIndicator } = await import("../model/git-store");
    const repo = "/background";
    const alias = "/background/inline";
    const git = useGitStore.getState();
    const status = {
      repository: repo,
      branch: "main",
      ahead: 0,
      behind: 0,
      files: [],
      hasStaged: false,
      hasUnstaged: false,
      hasConflicts: false,
      tracking: "origin/main",
      totalFiles: 0,
      omittedFiles: 0,
    };
    git.applyStatus(alias, status);
    recordGitOperationOutcome({
      repository: repo,
      active: true,
      report: null,
      error: null,
    });
    expect(selectIndicator(useGitStore.getState(), alias)).toBe("syncing");
    recordGitOperationOutcome({
      repository: repo,
      active: false,
      report: null,
      error: "git pull failed: Could not resolve hostname fixture.invalid",
    });
    const cause = useGitStore.getState().syncError[repo];
    expect(cause.includes("Could not resolve hostname")).toBe(true);
    git.applyRemoteStatus(alias, status);
    expect(selectIndicator(useGitStore.getState(), alias)).toBe("error");
    expect(useGitStore.getState().syncError[repo]).toBe(cause);
    expect(useGitStore.getState().remoteChecked[repo]).toBe(true);
    recordGitOperationOutcome({
      repository: repo,
      active: true,
      report: null,
      error: null,
    });
    recordGitOperationOutcome({
      repository: repo,
      active: false,
      report: { type: "success", publishedHead: "sha", remoteStatus: status },
      error: null,
    });
    expect(selectIndicator(useGitStore.getState(), alias)).toBe("clean");
    git.clear(alias);
    git.clear(repo);
  });

  test("a background refusal by Spaces is a stop of the project, not a sync error", async () => {
    const { recordGitOperationOutcome } =
      await import("./git-operation-events");
    const { selectIndicator } = await import("../model/git-store");
    const repo = "/blocked-project";
    const spaces = [
      { path: "compliance", class: "local_commits" as const },
      { path: "legal", class: "missing" as const },
    ];
    recordGitOperationOutcome({
      repository: repo,
      active: false,
      report: null,
      error: {
        kind: "git_publication_blocked",
        repository: repo,
        reason: "spaces",
        spaces,
      },
    });
    expect(useGitStore.getState().publicationBlock[repo]).toEqual({
      project: repo,
      spaces,
    });
    expect(useGitStore.getState().syncError[repo] === undefined).toBe(true);
    expect(selectIndicator(useGitStore.getState(), repo)).toBe("clean");
    // The next sync of the project starts without the previous list.
    recordGitOperationOutcome({
      repository: repo,
      active: true,
      report: null,
      error: null,
    });
    expect(useGitStore.getState().publicationBlock[repo] === undefined).toBe(
      true,
    );
    // A refusal for a project reason keeps the existing error text.
    recordGitOperationOutcome({
      repository: repo,
      active: false,
      report: null,
      error: {
        kind: "git_publication_blocked",
        repository: repo,
        reason: "target_changed",
      },
    });
    expect(useGitStore.getState().syncError[repo]).toBe(
      m.git_publication_target_changed(),
    );
    expect(useGitStore.getState().publicationBlock[repo] === undefined).toBe(
      true,
    );
    useGitStore.getState().clear(repo);
  });

  test("overlapping publication reads run one at a time, keep the newest result and unknown remains distinct", async () => {
    const path = "/inspection-order";
    const responses: ((value: unknown) => void)[] = [];
    mockNativeIpc(
      () =>
        new Promise((resolve) => {
          responses.push(resolve);
        }),
    );
    try {
      const first = refreshGitPublication(path);
      const second = refreshGitPublication(path);
      await Promise.resolve();
      // The second read starts after the first ends (DF-289 R2).
      expect(responses.length).toBe(1);
      responses[0]({
        childHead: "old",
        child: "published",
        parent: { repository: "/root", pointer: "published" },
      });
      await first;
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(responses.length).toBe(2);
      responses[1]({
        childHead: "new",
        child: "unknown",
        inspectionError: "git fetch failed: offline",
        parent: { repository: "/root", pointer: "local" },
      });
      await second;
      const value = useGitStore.getState().publications[path];
      expect(value.childHead).toBe("new");
      expect(value.child).toBe("unknown");
      expect(value.inspectionError?.includes("offline")).toBe(true);
      expect(parentRecoveryAction(value)).toBe("sync");
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });
  test("unknown sync outcome reads back host state without repeating sync", async () => {
    const path = "/unknown-sync";
    const status = {
      repository: path,
      branch: "main",
      ahead: 0,
      behind: 0,
      hasStaged: false,
      hasUnstaged: false,
      hasConflicts: false,
      tracking: "origin/main",
      files: [],
    };
    const calls: string[] = [];
    mockNativeIpc(async (command) => {
      calls.push(command);
      if (command === "git_sync") throw { class: "operation_outcome_unknown" };
      if (command === "git_status") return { ...status, repository: path };
      if (
        command === "git_sync_preflight" ||
        command === "git_publication_status"
      )
        return null;
      throw new Error(command);
    });
    try {
      const outcome = await syncSpace(path);
      expect(outcome.type).toBe("Unknown");
      expect(calls.filter((name) => name === "git_sync")).toHaveLength(1);
      expect(calls).toContain("git_status");
      expect(calls).toContain("git_sync_preflight");
      expect(calls).toContain("git_publication_status");
      expect(calls).not.toContain("git_fetch_status");
      expect(useGitStore.getState().syncError[path]).toBe(
        m.runtime_error_outcome_unknown(),
      );
    } finally {
      clearNativeMocks();
      useGitStore.getState().clear(path);
    }
  });
}
