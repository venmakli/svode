import { expect, test } from "bun:test";
import { toast } from "sonner";
import * as m from "@/paraglide/messages.js";
import type { VariableMutationResult } from "../model/app-variables";
import * as bunTest from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useLayoutEffect } from "react";
import { JSDOM } from "jsdom";
import {
  clearNativeMocks,
  emitNativeTestEvent as emit,
  mockNativeIpc,
} from "@/platform/native/testing";
import { variableFixture, catalogFixture } from "../model/testing/variables";
import { sameSource, type VariableSource } from "../model/app-variables";
import type { AppVariableEntry } from "../model";
import type { LfsMissing } from "@/features/space";
import type { UseSpaceStorageSettingsResult } from "./use-space-storage-settings";

if (process.env.SVODE_S3_TEST !== "1") {
  test("Storage S3 DOM and async lifecycle", () => {
    const child = spawnSync(
      process.execPath,
      ["test", "--timeout", "30000", fileURLToPath(import.meta.url)],
      { env: { ...process.env, SVODE_S3_TEST: "1" }, encoding: "utf8" },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  }, 120000);
} else {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    pretendToBeVisual: true,
    url: "http://localhost/",
  });
  const restore = installDomGlobals(dom);
  bunTest.afterAll(() => {
    restore();
    dom.window.close();
  });
  const { createRoot } = await import("react-dom/client");
  const { useSpaceStorageSettings } =
    await import("./use-space-storage-settings");
  const { StorageS3Group } = await import("../ui/storage-s3-group");
  const target = {
    endpoint: "https://s3.test",
    bucket: "existing",
    region: "region",
    prefix: "same/objects",
  };
  const event = "app-settings:variables-changed";
  const library = (name: string): VariableSource => ({
    owner: { scope: "global" },
    name,
  });
  const project = (name: string): VariableSource => ({
    owner: { scope: "project" },
    name,
  });

  async function setup(
    saved = false,
    strategy: "local" | "lfs-s3" = "lfs-s3",
    diagnosticsActive = false,
  ) {
    let state!: UseSpaceStorageSettingsResult;
    const fixture = {
      entries: [
        { name: "ACCESS", kind: "secret", hasValue: true, usedIn: [] },
        {
          name: "SECRET",
          kind: "secret",
          hasValue: true,
          usedIn: [{ ownerDirectory: "/repo/app", referenceName: "TOKEN" }],
        },
        {
          name: "PLAIN",
          kind: "variable",
          hasValue: true,
          value: "plain",
          usedIn: [],
        },
      ].map((e) =>
        variableFixture(
          { ...e, kind: e.kind as "secret" | "variable" },
          e.name === "PLAIN" ? { scope: "project" } : { scope: "global" },
        ),
      ) as AppVariableEntry[],
      bindings: saved
        ? { accessKey: library("ACCESS"), secretKey: library("SECRET") }
        : null,
      calls: [] as { command: string; args: Record<string, unknown> }[],
      failSave: false,
      mutationResult: {
        effects: [],
      } as VariableMutationResult,
      failCatalog: false,
      checkGate: null as Promise<void> | null,
      mutationGate: null as Promise<void> | null,
      bindingGate: null as Promise<void> | null,
      lfsDeclaration: "published" as string,
      projectStrategy: null as "local" | "in-git" | null,
      projectReads: 0,
      localFiles: 0 as number | "fail",
      lfsMissing: null as LfsMissing | null,
      lfsReadGate: null as Promise<void> | null,
    };
    mockNativeIpc(
      async (command, rawArgs = {}) => {
        const args = rawArgs as Record<string, unknown>;
        if (command === "get_assets_config" && args.spaceId == null)
          fixture.projectReads += 1;
        if (command === "get_assets_config")
          return {
            strategy:
              args.spaceId == null
                ? (fixture.projectStrategy ?? strategy)
                : strategy,
            s3: target,
            defaultS3Prefix: "default",
            inheritedFromProject: args.spaceId === "inline",
            ownerSpaceId: args.spaceId === "inline" ? null : args.spaceId,
            binaryRouting: {
              status: "v1",
              version: 1,
              lfsExtensions: ["png"],
              lfsThresholdBytes: null,
              localExtensions: ["jpg"],
            },
          };
        if (command === "count_local_files") {
          fixture.calls.push({ command, args });
          if (fixture.localFiles === "fail") throw new Error("status failed");
          return fixture.localFiles;
        }
        if (command === "git_check_availability")
          return { git: true, gitLfs: true };
        if (command === "get_lfs_status") {
          const missing = fixture.lfsMissing;
          await fixture.lfsReadGate;
          return {
            state:
              fixture.bindings &&
              Object.values(fixture.bindings).every((source) =>
                fixture.entries.some(
                  (entry) =>
                    sameSource(entry.source, source) &&
                    entry.kind === "secret" &&
                    entry.hasValue,
                ),
              )
                ? "ready"
                : "missing-creds",
            missing,
            gitLfsAvailable: true,
            gitLfsVersion: "3.7.1",
          };
        }
        if (command === "diagnose_lfs_policy")
          return {
            managedPolicyCurrent: true,
            uncoveredPaths: [],
            truncatedCount: 0,
            lfsDeclaration: fixture.lfsDeclaration,
          };
        if (command === "get_s3_bindings") {
          const snapshot = args.spaceId === "other" ? null : fixture.bindings;
          await fixture.bindingGate;
          return {
            bindings: snapshot,
            ready: !!snapshot,
            error: snapshot ? null : "Configure S3 again",
          };
        }
        if (command === "get_app_variables") {
          if (fixture.failCatalog) throw new Error("Keychain denied");
          return catalogFixture(
            structuredClone(
              fixture.entries.filter(
                (entry) =>
                  entry.source.owner.scope !== "global" ||
                  args.includeGlobal === true,
              ),
            ),
            (args.scope as { spaceId?: string })?.spaceId
              ? {
                  scope: "space",
                  id: (args.scope as { spaceId: string }).spaceId,
                }
              : { scope: "project" },
          );
        }
        if (command === "upsert_app_variable") {
          fixture.calls.push({ command, args });
          await fixture.mutationGate;
          const input = args.input as {
            source: VariableSource;
            kind: "secret";
            operation: "create" | "edit";
            mode: "local" | "git";
            value?: string;
          };
          const existing = fixture.entries.find((item) =>
            sameSource(item.source, input.source),
          );
          if (input.operation === "create" && existing)
            throw new Error("collision");
          if (input.operation === "edit" && existing?.kind !== "secret")
            throw new Error("changed");
          if (!existing)
            fixture.entries.push(
              variableFixture(
                {
                  name: input.source.name,
                  kind: "secret",
                  hasValue: Boolean(input.value),
                  mode: input.mode,
                  usedIn: [],
                },
                input.source.owner,
              ),
            );
          return fixture.mutationResult;
        }
        if (command === "check_s3_bindings") {
          fixture.calls.push({ command, args });
          await fixture.checkGate;
          return true;
        }
        if (command === "set_assets_strategy") {
          fixture.calls.push({ command, args });
          if (fixture.failSave) throw new Error("write failed");
          fixture.bindings = args.s3Bindings as typeof fixture.bindings;
          await emit(event);
          return { warnings: [] };
        }
        throw new Error(`Unexpected command ${command}`);
      },
      { shouldMockEvents: true },
    );
    const container = dom.window.document.createElement("div");
    dom.window.document.body.append(container);
    const root = createRoot(container);
    function Harness({
      spaceId = null,
      open = true,
      projectSettingKey,
    }: {
      spaceId?: string | null;
      open?: boolean;
      projectSettingKey?: string;
    }) {
      const value = useSpaceStorageSettings({
        open,
        diagnosticsActive,
        spacePath: "/repo",
        projectPath: "/repo",
        currentSpaceId: spaceId,
        isRoot: !spaceId,
        projectSettingKey,
      });
      useLayoutEffect(() => {
        state = value;
      });
      return <StorageS3Group settings={value} />;
    }
    async function render(
      spaceId: string | null = null,
      open = true,
      projectSettingKey?: string,
    ) {
      await act(async () => {
        root.render(
          <Harness
            spaceId={spaceId}
            open={open}
            projectSettingKey={projectSettingKey}
          />,
        );
        await tick();
        await tick();
      });
    }
    await render();
    return {
      fixture,
      get state() {
        return state;
      },
      container,
      render,
      async cleanup() {
        await act(async () => root.unmount());
        container.remove();
        clearNativeMocks();
      },
    };
  }

  test("old target survives; draft check and failed save retry reuse explicitly created Secrets", async () => {
    const h = await setup();
    try {
      toast.dismiss();
      h.fixture.mutationResult = {
        effects: [
          {
            ownerPath: "/repo",
            config: { status: "failed", message: "sanitized" },
            rootPointer: null,
          },
        ],
      };

      expect(h.state.s3Prefix).toBe("same/objects");
      expect(h.state.s3.bindings.accessKey.name).toBe("");
      expect(h.state.canSaveS3).toBe(false);
      await act(async () => {
        h.state.s3.begin("accessKey", false);
      });
      await act(async () => {
        h.state.s3.updateDraft({
          ...h.state.s3.editor!.draft,
          name: "NEW_ACCESS",
          value: "private-test-value",
        });
      });
      await act(async () => {
        await h.state.s3.submit();
      });
      expect(h.state.s3.bindings.accessKey.name).toBe("NEW_ACCESS");
      expect(
        toast
          .getToasts()
          .some(
            (item) =>
              "title" in item &&
              item.title === m.app_variables_git_commit_failed(),
          ),
      ).toBe(true);
      expect(h.fixture.bindings).toBe(null);
      await act(async () => h.state.s3.select("secretKey", library("SECRET")));
      await act(async () => {
        await h.state.testS3();
      });
      expect(h.state.s3.testState).toBe("ok");
      const check = h.fixture.calls.find(
        (call) => call.command === "check_s3_bindings",
      )!;
      expect(check.args.bindings).toEqual({
        accessKey: project("NEW_ACCESS"),
        secretKey: library("SECRET"),
      });
      expect(JSON.stringify(check.args).includes("private-test-value")).toBe(
        false,
      );
      h.fixture.failSave = true;
      await act(async () => {
        await h.state.saveS3();
      });
      expect(h.fixture.bindings).toBe(null);
      expect(h.state.s3.bindings.accessKey.name).toBe("NEW_ACCESS");
      h.fixture.failSave = false;
      await act(async () => {
        await h.state.saveS3();
        await tick();
      });
      expect(h.fixture.bindings?.accessKey.name).toBe("NEW_ACCESS");
      expect(
        h.fixture.calls.filter((call) => call.command === "upsert_app_variable")
          .length,
      ).toBe(1);
      expect(
        JSON.stringify(
          h.fixture.calls.filter(
            (call) => call.command === "set_assets_strategy",
          ),
        ).includes("private-test-value"),
      ).toBe(false);
      await h.render(null, false);
      await h.render();
      expect(h.state.s3.bindings.accessKey.name).toBe("NEW_ACCESS");
      await act(async () => {
        await h.state.testS3();
      });
      expect(h.state.s3.testState).toBe("ok");
      expect(
        h.container.querySelectorAll('input[type="password"]').length,
      ).toBe(0);
    } finally {
      await h.cleanup();
    }
  });

  test("fixed Secret editor preserves blank values, collision, draft and cancel focus", async () => {
    const h = await setup(true);
    try {
      const edit = Array.from(
        h.container.querySelectorAll<HTMLButtonElement>("button"),
      ).find((button) => button.textContent === "Edit")!;
      await act(async () => edit.click());
      expect(h.state.canSaveS3).toBe(false);
      expect(h.container.querySelectorAll("form").length).toBe(1);
      expect(h.container.querySelector('[data-slot="toggle-group"]')).toBe(
        null,
      );
      expect(h.state.s3.editor!.draft.value).toBe("");
      await act(async () => {
        await h.state.s3.submit();
      });
      const write = h.fixture.calls.find(
        (call) => call.command === "upsert_app_variable",
      )!;
      expect((write.args.input as Record<string, unknown>).value).toBe(
        undefined,
      );
      await act(async () => {
        h.state.s3.begin("secretKey", false);
      });
      await act(async () => {
        h.state.s3.updateDraft({
          ...h.state.s3.editor!.draft,
          name: "PLAIN",
          value: "draft",
        });
      });
      expect(h.state.s3.collision).toBe(true);
      expect(h.state.s3.canSubmit).toBe(false);
      await act(async () => {
        await emit(event);
        await tick();
      });
      expect(h.state.s3.editor!.draft.value).toBe("draft");
      await act(async () => {
        h.state.s3.cancel();
      });
      await act(async () => edit.click());
      await act(async () => {
        h.container.querySelector("form")!.dispatchEvent(
          new dom.window.KeyboardEvent("keydown", {
            key: "Escape",
            bubbles: true,
          }),
        );
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 30));
      });
      expect(h.state.s3.editor).toBe(null);
      expect(dom.window.document.activeElement).toBe(edit);
    } finally {
      await h.cleanup();
    }
  });

  test("rotation/kind changes invalidate checks; late check cannot verify changed target", async () => {
    const h = await setup(true);
    try {
      await act(async () => {
        await h.state.testS3();
      });
      expect(h.state.s3.testState).toBe("ok");
      await act(async () => {
        await emit(event);
        await tick();
      });
      expect(h.state.s3.testState).toBe("idle");
      const gate = deferred();
      h.fixture.checkGate = gate.promise;
      let checking!: Promise<void>;
      await act(async () => {
        checking = h.state.testS3();
      });
      await act(async () => {
        h.state.setS3Bucket("new-target");
      });
      await act(async () => {
        gate.resolve();
        await checking;
      });
      expect(h.state.s3.testState).toBe("idle");
      expect(h.state.s3.bindings.secretKey.name).toBe("SECRET");
      await act(async () => {
        h.fixture.entries.find((item) => item.name === "SECRET")!.kind =
          "variable";
        await emit(event);
        await tick();
      });
      expect(h.state.canSaveS3).toBe(false);
      expect(h.container.textContent!.includes("different type")).toBe(true);
      expect(h.state.lfsState).toBe("missing-creds");
      await act(async () => {
        h.fixture.entries.find((item) => item.name === "SECRET")!.kind =
          "secret";
        await emit(event);
        await tick();
      });
      expect(h.state.canSaveS3).toBe(true);
      await act(async () => {
        h.state.setS3Prefix("new-prefix");
      });
      expect(h.state.s3.bindings.secretKey.name).toBe("SECRET");
    } finally {
      await h.cleanup();
    }
  });

  test("pending writes block repeats/cancel; late old owner completion preserves current bindings", async () => {
    const h = await setup(true);
    try {
      await act(async () => {
        h.state.s3.begin("secretKey", true);
      });
      const gate = deferred();
      h.fixture.mutationGate = gate.promise;
      let saving!: Promise<boolean>;
      await act(async () => {
        saving = h.state.s3.submit();
      });
      expect(h.state.s3.pending).toBe(true);
      expect(h.state.s3.cancel()).toBe(false);
      await act(async () => {
        await h.state.s3.submit();
      });
      expect(
        h.fixture.calls.filter((call) => call.command === "upsert_app_variable")
          .length,
      ).toBe(1);
      await h.render("other");
      await act(async () => {
        gate.resolve();
        await saving;
      });
      expect(h.state.s3.editor).toBe(null);
      expect(h.state.s3.bindings.secretKey.name).toBe("");
      expect(h.state.s3.pending).toBe(false);
      await h.render("inline");
      expect(h.state.canSaveS3).toBe(false);
      await act(async () => {
        h.state.s3.begin("secretKey", false);
      });
      expect(h.state.s3.editor).toBe(null);
    } finally {
      await h.cleanup();
    }
  });

  test("catalog failure/retry keeps the selected pair and editor input; late owner reads are ignored", async () => {
    const h = await setup(true);
    try {
      await act(async () => {
        h.state.s3.select("accessKey", library("SECRET"));
      });
      await act(async () => {
        h.state.s3.begin("secretKey", true);
      });
      await act(async () => {
        h.state.s3.updateDraft({
          ...h.state.s3.editor!.draft,
          value: "unsaved",
        });
      });
      h.fixture.failCatalog = true;
      await act(async () => {
        await emit(event);
        await tick();
      });
      expect(h.state.s3.variables.problem?.category).toBe("unknown");
      expect(h.state.canSaveS3).toBe(false);
      expect(h.container.querySelector('input[type="password"]') !== null).toBe(
        true,
      );
      h.fixture.failCatalog = false;
      await act(async () => {
        h.state.s3.retry();
        await tick();
      });
      expect(h.state.s3.bindings.accessKey.name).toBe("SECRET");
      expect(h.state.s3.editor!.draft.value).toBe("unsaved");
      const gate = deferred();
      h.fixture.bindingGate = gate.promise;
      await act(async () => {
        await emit(event);
      });
      await h.render("other");
      expect(h.state.s3.loaded).toBe(false);
      await act(async () => {
        gate.resolve();
        await tick();
      });
      expect(h.state.s3.bindings.secretKey.name).toBe("");
    } finally {
      await h.cleanup();
    }
  });

  test("same-name sources stay pinned and empty Git Secrets block S3", async () => {
    const h = await setup(true);
    const child: VariableSource = {
      owner: { scope: "space", id: "child" },
      name: "SECRET",
    };
    try {
      await h.render("child");
      await act(async () => {
        h.fixture.entries.push(
          variableFixture(
            { name: "SECRET", kind: "secret", mode: "git", hasValue: false },
            child.owner,
          ),
        );
        h.fixture.entries.push(
          variableFixture({ name: "SECRET", kind: "secret" }),
        );
        await emit(event);
        await tick();
      });
      expect(h.state.s3.bindings.secretKey).toEqual(library("SECRET"));
      expect(h.state.canSaveS3).toBe(true);
      await act(async () => h.state.s3.select("secretKey", child));
      expect(h.state.canSaveS3).toBe(false);
      await act(async () => h.state.s3.begin("secretKey", true));
      expect(h.state.s3.editor!.draft.owner).toEqual(child.owner);
      expect(h.state.s3.editor!.draft.storage).toBe("git");
      expect(h.state.s3.canSubmit).toBe(true);
      await act(async () => h.state.s3.cancel());
      await act(async () => {
        h.fixture.entries.find((e) => sameSource(e.source, child))!.hasValue =
          true;
        await emit(event);
        await tick();
      });
      expect(h.state.canSaveS3).toBe(true);
      await act(async () => h.state.s3.begin("secretKey", false));
      expect(h.state.s3.editor!.draft.owner).toEqual(child.owner);
      await act(async () =>
        h.state.s3.updateDraft({
          ...h.state.s3.editor!.draft,
          name: "DECLARATION",
          storage: "git",
        }),
      );
      await act(async () => {
        await h.state.s3.submit();
      });
      expect(h.state.s3.bindings.secretKey).toEqual({
        owner: child.owner,
        name: "DECLARATION",
      });
      expect(h.state.canSaveS3).toBe(false);
    } finally {
      await h.cleanup();
    }
  });

  test("explicit reread preserves a stale draft and rejects a source changed to ordinary", async () => {
    const h = await setup(true);
    try {
      await act(async () => h.state.s3.begin("secretKey", true));
      await act(async () =>
        h.state.s3.updateDraft({ ...h.state.s3.editor!.draft, value: "draft" }),
      );
      await act(async () => {
        h.fixture.entries.find((e) => e.name === "SECRET")!.revision = "r2";
        await emit(event);
        await tick();
      });
      expect(h.state.s3.canSubmit).toBe(false);
      await act(async () => {
        await h.state.s3.reviewLatest();
      });
      expect(h.state.s3.editor!.draft.value).toBe("draft");
      expect(h.state.s3.editor!.draft.revision).toBe("r2");
      expect(h.state.s3.canSubmit).toBe(true);
      await act(async () => {
        h.fixture.entries.find((e) => e.name === "SECRET")!.kind = "variable";
        await emit(event);
        await tick();
      });
      await act(async () => {
        await h.state.s3.reviewLatest();
      });
      expect(h.state.s3.canSubmit).toBe(false);
      expect(h.state.s3.editor!.draft.value).toBe("draft");
    } finally {
      await h.cleanup();
    }
  });

  test("the LFS status reads the files left and follows the event of its repository", async () => {
    const missing: LfsMissing = {
      files: [{ path: "clips/video.mov", size: 104_857_600 }],
      bytes: 104_857_600,
      stop: { kind: "unreachable" },
    };
    const h = await setup(true);
    const report = (spaceId: string | null, next: LfsMissing | null) =>
      act(async () => {
        await emit("space:lfs_state_changed", {
          projectPath: "/repo",
          spaceId,
          state: "ready",
          missing: next,
        });
        await tick();
      });
    try {
      expect(h.state.lfsState).toBe("ready");
      expect(h.state.lfsMissing).toBe(null);
      await report(null, missing);
      expect(h.state.lfsMissing).toEqual(missing);
      await report("other-space", null);
      expect(h.state.lfsMissing).toEqual(missing);
      await report(null, null);
      expect(h.state.lfsMissing).toBe(null);

      const gate = deferred();
      h.fixture.lfsReadGate = gate.promise;
      await h.render("docs");
      await report("docs", missing);
      await act(async () => {
        gate.resolve();
        await tick();
      });
      expect(h.state.lfsState).toBe("ready");
      expect(h.state.lfsMissing).toEqual(missing);

      h.fixture.lfsMissing = missing;
      await h.render("other");
      expect(h.state.lfsMissing).toEqual(missing);
    } finally {
      await h.cleanup();
    }
  });

  test("missing LFS declaration enables re-applying the saved S3 target unchanged", async () => {
    const h = await setup(true, "lfs-s3", true);
    try {
      expect(h.state.lfsPolicyDiagnostic?.lfsDeclaration).toBe("published");
      expect(h.state.canUpdateLfsPolicy).toBe(false);

      h.fixture.lfsDeclaration = "missing";
      await act(async () => {
        await h.state.refreshLfsPolicyDiagnostic();
      });
      expect(h.state.canUpdateLfsPolicy).toBe(true);
      await act(async () => {
        await h.state.updateLfsPolicy();
      });
      const save = h.fixture.calls.find(
        (call) => call.command === "set_assets_strategy",
      )!;
      expect(save.args.strategy).toBe("lfs-s3");
      expect(save.args.s3Config).toEqual(target);
      expect(save.args.s3Bindings).toBe(null);
    } finally {
      await h.cleanup();
    }
  });

  test("a space block rereads the project setting after the project applies a strategy", async () => {
    const h = await setup(false, "local");
    try {
      await h.render("repo-space", true, "local");
      expect(h.state.projectConfigStatus).toBe("loaded");
      expect(h.state.projectDefaultApplied).toBe(true);
      const reads = h.fixture.projectReads;

      h.fixture.projectStrategy = "in-git";
      await h.render("repo-space", true, "in-git");
      expect(h.fixture.projectReads).toBe(reads + 1);
      expect(h.state.projectConfigStatus).toBe("loaded");
      expect(h.state.projectDefaultApplied).toBe(false);
    } finally {
      await h.cleanup();
    }
  });

  test("leaving local asks with the count of local files, or without it when counting fails", async () => {
    const h = await setup(false, "local");
    try {
      await h.render("repo-space");
      h.fixture.localFiles = 12;
      await act(async () => {
        await h.state.selectStrategy("in-git");
      });
      await act(async () => {
        await h.state.applySelectedStrategy();
      });
      expect(h.state.pendingStrategy).toBe("in-git");
      expect(h.state.pendingLocalFileCount).toBe(12);
      expect(
        h.fixture.calls.find((call) => call.command === "count_local_files")
          ?.args,
      ).toEqual({ projectPath: "/repo", spaceId: "repo-space" });
      await act(async () => h.state.cancelPendingStrategy());
      expect(h.state.pendingStrategy).toBe(null);
      expect(
        h.fixture.calls.some((call) => call.command === "set_assets_strategy"),
      ).toBe(false);

      h.fixture.localFiles = "fail";
      await act(async () => {
        await h.state.selectStrategy("in-git");
      });
      await act(async () => {
        await h.state.applySelectedStrategy();
      });
      expect(h.state.pendingStrategy).toBe("in-git");
      expect(h.state.pendingLocalFileCount).toBe(null);
      await act(async () => {
        await h.state.confirmPendingStrategy();
      });
      const save = h.fixture.calls.find(
        (call) => call.command === "set_assets_strategy",
      )!;
      expect(save.args.strategy).toBe("in-git");
      expect(save.args.spaceId).toBe("repo-space");
    } finally {
      await h.cleanup();
    }
  });

  test("new S3 strategy binds only after confirmation and preserves selected owner", async () => {
    const h = await setup(false, "local");
    try {
      await h.render("repo-space");
      await act(async () => {
        await h.state.selectStrategy("lfs-s3");
      });
      await act(async () => {
        h.state.s3.select("accessKey", library("ACCESS"));
        h.state.s3.select("secretKey", library("SECRET"));
      });
      expect(h.state.canSaveS3).toBe(true);
      await act(async () => {
        await h.state.saveS3();
      });
      expect(h.state.pendingStrategy).toBe("lfs-s3");
      expect(h.fixture.bindings).toBe(null);
      await act(async () => {
        await h.state.confirmPendingStrategy();
      });
      const save = h.fixture.calls.find(
        (call) => call.command === "set_assets_strategy",
      )!;
      expect(save.args.spaceId).toBe("repo-space");
      expect(save.args.s3Config).toEqual(target);
      expect(save.args.s3Bindings).toEqual({
        accessKey: library("ACCESS"),
        secretKey: library("SECRET"),
      });
    } finally {
      await h.cleanup();
    }
  });
}

function tick() {
  return new Promise<void>((resolve) => setTimeout(resolve, 0));
}
function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function installDomGlobals(dom: JSDOM) {
  const values: Record<string, unknown> = {
    ResizeObserver: class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
    CustomEvent: dom.window.CustomEvent,
    DocumentFragment: dom.window.DocumentFragment,
    HTMLSelectElement: dom.window.HTMLSelectElement,
    HTMLOptionElement: dom.window.HTMLOptionElement,
    Element: dom.window.Element,
    Event: dom.window.Event,
    HTMLElement: dom.window.HTMLElement,
    HTMLInputElement: dom.window.HTMLInputElement,
    HTMLButtonElement: dom.window.HTMLButtonElement,
    MutationObserver: dom.window.MutationObserver,
    Node: dom.window.Node,
    NodeFilter: dom.window.NodeFilter,
    getComputedStyle: dom.window.getComputedStyle.bind(dom.window),
    requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
    cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
    IS_REACT_ACT_ENVIRONMENT: true,
    document: dom.window.document,
    navigator: dom.window.navigator,
    window: dom.window,
  };
  const previous = new Map<string, PropertyDescriptor | undefined>();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value,
      writable: true,
    });
  }
  return () => {
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  };
}
