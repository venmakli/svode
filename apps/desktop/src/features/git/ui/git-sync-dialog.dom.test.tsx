import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createTestDom } from "@/shared/testing/dom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

if (process.env.SVODE_SYNC_DIALOG_DOM !== "1") {
  test("light Git sync Dialog and the sync control of the rhythm", () => {
    const child = spawnSync(
      process.execPath,
      ["test", fileURLToPath(import.meta.url)],
      {
        env: { ...process.env, SVODE_SYNC_DIALOG_DOM: "1" },
        encoding: "utf8",
      },
    );
    if (child.status !== 0) throw new Error(child.stdout + child.stderr);
    expect(child.status).toBe(0);
  });
} else {
  let openingEpoch = 1;
  let activeSpacePath = "/project";
  let activeRootPath = "/project";
  const space = {
    get activeRootPath() {
      return activeRootPath;
    },
  };
  mock.module("@/features/space", () => ({
    getRootOpeningEpoch: () => openingEpoch,
    selectActiveSpacePath: () => activeSpacePath,
    getSpaceSnapshot: () => ({ ...space, activeSpacePath }),
    useSpace: (select: (value: typeof space) => unknown) =>
      select({ ...space, activeSpacePath } as typeof space),
  }));
  mock.module("sonner", () => ({
    toast: Object.assign(() => {}, {
      error: () => {},
      info: () => {},
      success: () => {},
      warning: () => {},
      dismiss: () => {},
    }),
  }));

  const local = (path: string) => ({
    status: "local",
    repositoryId: path,
    generation: 1,
    checkedAt: null,
    expiresAt: null,
    lastKnownStatus: null,
    reason: null,
  });

  test("the Dialog names the branch with the last sync, what waits, and leads to the automation settings", async () => {
    const dom = await createTestDom();
    const path = "/project";
    activeSpacePath = path;
    let ahead = 0;
    let behind = 0;
    let autoSync = true;
    let lastSynced: number | null = null;
    mockNativeIpc(
      async (command) => {
        if (command === "git_get_user_policy") return { autoSync };
        if (command === "git_get_remote")
          return "https://example.test/project.git";
        if (command === "git_publication_status") return null;
        if (command === "git_sync_preflight") return null;
        if (command === "git_last_synced") return lastSynced;
        if (command === "repository_access_get") return local(path);
        if (command === "git_fetch_status" || command === "git_status")
          return { branch: "main", ahead, behind, files: [] };
        if (command === "git_unpushed_commits")
          return Array.from({ length: ahead }, (_, index) => ({
            sha: `sha${index}`,
            message: `Edited page ${index + 1}`,
            author: "Fixture",
            timestamp: "0",
          }));
        throw new Error(command);
      },
      { shouldMockEvents: true },
    );
    const { useGitStore } = await import("../model/git-store");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
    const m = await import("@/paraglide/messages.js");
    const previousLocale = getLocale();
    const settings: string[] = [];
    const settle = () =>
      act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 30));
      });
    const dialog = () =>
      dom.document.querySelector<HTMLElement>("[role=dialog]");
    const open = async () => {
      await act(async () => {
        dom.document
          .querySelector<HTMLButtonElement>("[data-repository-control]")!
          .click();
      });
      await settle();
    };
    const close = async () => {
      await act(async () => {
        dom.document.dispatchEvent(
          new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }),
        );
      });
      await settle();
    };
    try {
      for (const locale of ["en", "ru"] as const) {
        await setLocale(locale, { reload: false });
        useGitStore.getState().clear(path);
        ahead = 0;
        behind = 0;
        autoSync = true;
        lastSynced = null;
        await dom.render(
          <TooltipProvider>
            <GitSyncStatusWidget
              key={locale}
              repositoryPath={path}
              onOpenRepositorySettings={(target) => settings.push(target)}
            />
          </TooltipProvider>,
        );
        await settle();
        await open();

        // Not synced yet, everything checked and nothing waits.
        expect(dialog()!.querySelector("h2")?.textContent).toBe(
          m.git_sync_modal_title(),
        );
        expect(
          dialog()!.querySelector("[data-git-last-synced]")?.textContent,
        ).toBe(m.git_sync_dialog_never_synced({ branch: "main" }));
        if (locale === "ru")
          expect(
            dialog()!.querySelector("[data-git-last-synced]")?.textContent,
          ).toBe("main · ещё не синхронизировано");
        expect(
          dialog()!.querySelector("[data-git-sync-nothing]")?.textContent,
        ).toBe(m.git_sync_dialog_nothing());
        // Normal access shows no access row and no repository path.
        expect(
          dialog()!.querySelector("[data-repository-access-section]"),
        ).toBe(null);
        expect(dialog()!.textContent?.includes("/project")).toBe(false);
        expect(dialog()!.querySelector("[role=checkbox]")).toBe(null);
        const auto = dialog()!.querySelector("[data-git-auto-sync]")!;
        expect(auto.getAttribute("data-git-auto-sync")).toBe("on");
        expect(auto.textContent).toBe(
          `${m.git_sync_dialog_auto_on()}·${m.git_sync_dialog_configure()}`,
        );
        expect(
          Array.from(dialog()!.querySelectorAll("button")).some(
            (button) => button.textContent === m.git_sync_action(),
          ),
        ).toBe(true);

        // A finished background sync brings its time.
        await act(async () => {
          recordGitOperationOutcome({
            repository: path,
            active: false,
            background: true,
            report: { type: "success", publishedHead: "sha" },
            error: null,
            syncedAt: Date.now() - 5 * 60_000,
          });
        });
        await settle();
        const synced = dialog()!.querySelector(
          "[data-git-last-synced]",
        )?.textContent;
        expect(synced?.startsWith("main · ")).toBe(true);
        expect(
          synced === m.git_sync_dialog_never_synced({ branch: "main" }),
        ).toBe(false);
        expect(synced?.includes("5")).toBe(true);
        await close();

        // Outgoing commits by title and the number of incoming ones.
        ahead = 2;
        behind = 3;
        autoSync = false;
        await open();
        expect(
          dialog()!.querySelector("[data-git-sync-outgoing] h3")?.textContent,
        ).toBe(m.git_sync_dialog_outgoing({ count: "2" }));
        expect(
          Array.from(
            dialog()!.querySelectorAll("[data-git-sync-outgoing] li"),
          ).map((row) => row.textContent),
        ).toEqual(["Edited page 1", "Edited page 2"]);
        expect(
          dialog()!.querySelector("[data-git-sync-incoming]")?.textContent,
        ).toBe(m.git_sync_dialog_incoming({ count: "3" }));
        expect(dialog()!.querySelector("[data-git-sync-nothing]")).toBe(null);
        // The toggle changed in the settings meanwhile.
        expect(
          dialog()!
            .querySelector("[data-git-auto-sync]")
            ?.getAttribute("data-git-auto-sync"),
        ).toBe("off");
        await act(async () => {
          dialog()!
            .querySelector<HTMLButtonElement>("[data-git-auto-sync-settings]")!
            .click();
        });
        await settle();
        expect(settings.at(-1)).toBe(path);
        expect(dialog()).toBe(null);
        await dom.render(null);
      }

      // The time of the last sync is read from the device on mount.
      useGitStore.getState().clear(path);
      lastSynced = Date.now() - 60 * 60_000;
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget key="stored" repositoryPath={path} />
        </TooltipProvider>,
      );
      await settle();
      expect(useGitStore.getState().lastSynced[path]).toBe(lastSynced);
    } finally {
      await dom.render(null);
      clearNativeMocks();
      useGitStore.getState().clear(path);
      await setLocale(previousLocale, { reload: false });
      await dom.dispose();
    }
  });

  test("only an explicit sync turns the control spinner on", async () => {
    const dom = await createTestDom();
    const path = "/project";
    activeSpacePath = path;
    mockNativeIpc(
      async (command) => {
        if (command === "git_get_user_policy") return { autoSync: true };
        if (command === "git_get_remote")
          return "https://example.test/project.git";
        if (command === "git_publication_status") return null;
        if (command === "git_sync_preflight") return null;
        if (command === "git_last_synced") return null;
        if (command === "repository_access_get") return local(path);
        if (command === "git_fetch_status" || command === "git_status")
          return { branch: "main", ahead: 0, behind: 0, files: [] };
        if (command === "git_unpushed_commits") return [];
        throw new Error(command);
      },
      { shouldMockEvents: true },
    );
    const { useGitStore } = await import("../model/git-store");
    const { recordGitOperationOutcome } =
      await import("../api/git-operation-events");
    const { GitSyncStatusWidget } = await import("./git-sync-status-widget");
    const { TooltipProvider } = await import("@/components/ui/tooltip");
    const settle = () =>
      act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
    const spinning = () =>
      dom.document.querySelector(
        "[data-repository-control] [data-git-sync-indicator] .animate-spin",
      ) !== null;
    const event = (active: boolean, background: boolean) =>
      act(async () => {
        recordGitOperationOutcome({
          repository: path,
          active,
          background,
          report: active ? null : { type: "success", publishedHead: "sha" },
          error: null,
          syncedAt: active ? null : Date.now(),
        });
      });
    try {
      await dom.render(
        <TooltipProvider>
          <GitSyncStatusWidget repositoryPath={path} />
        </TooltipProvider>,
      );
      await settle();
      expect(spinning()).toBe(false);

      // A background sync on opening a Space or by the timer stays quiet.
      await event(true, true);
      await settle();
      expect(spinning()).toBe(false);
      expect(
        dom.document
          .querySelector("[data-repository-control]")
          ?.getAttribute("aria-busy"),
      ).toBe("false");
      await event(false, true);
      await settle();
      expect(spinning()).toBe(false);

      // The explicit one shows that it runs.
      await event(true, false);
      await settle();
      expect(spinning()).toBe(true);
      await event(false, false);
      await settle();
      expect(spinning()).toBe(false);

      // So does an explicit sync of the frontend, a background one does not.
      const request = useGitStore.getState().beginSync(path, false);
      await settle();
      expect(spinning()).toBe(false);
      const explicit = useGitStore.getState().beginSync(path);
      await settle();
      expect(spinning()).toBe(true);
      explicit.finish();
      await settle();
      expect(spinning()).toBe(false);
      request.finish();
    } finally {
      await dom.render(null);
      clearNativeMocks();
      useGitStore.getState().clear(path);
      await dom.dispose();
    }
  });

  test("opening the Space and window focus are actions of the rhythm, and focus without sync shows the fetched counters", async () => {
    const dom = await createTestDom();
    activeSpacePath = "/project";
    const triggers: unknown[] = [];
    mockNativeIpc(
      async (command, args) => {
        if (command === "subscribe_git_transfer") return 1;
        if (command === "unsubscribe_git_transfer") return null;
        if (command === "git_sync_trigger") {
          triggers.push(args);
          return (args as { trigger: string }).trigger === "focused"
            ? {
                branch: "main",
                ahead: 0,
                behind: 4,
                files: [],
                repository: "/project",
              }
            : null;
        }
        throw new Error(command);
      },
      { shouldMockEvents: true },
    );
    const { useGitStore } = await import("../model/git-store");
    const { useAppGitFocus } = await import("../hooks/use-app-git-focus");
    function Host() {
      useAppGitFocus();
      return null;
    }
    const settle = () =>
      act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
    try {
      await dom.render(<Host />);
      await settle();
      expect(triggers).toEqual([{ spacePath: "/project", trigger: "opened" }]);
      await act(async () => {
        window.dispatchEvent(new window.Event("focus"));
      });
      await settle();
      expect(triggers.at(-1)).toEqual({
        spacePath: "/project",
        trigger: "focused",
      });
      expect(useGitStore.getState().remoteStatuses["/project"]?.behind).toBe(4);
    } finally {
      await dom.render(null);
      clearNativeMocks();
      useGitStore.getState().clear("/project");
      await dom.dispose();
    }
  });

  test("Git sync outcomes survive project switches without duplicating the observer", async () => {
    const dom = await createTestDom();
    const project = "/project";
    const nextProject = "/next";
    activeRootPath = project;
    activeSpacePath = project;
    mockNativeIpc((command) => {
      if (command === "subscribe_git_transfer") return 1;
      if (
        command === "unsubscribe_git_transfer" ||
        command === "git_sync_trigger"
      )
        return null;
      throw new Error(command);
    });
    const { useAppGitFocus } = await import("../hooks/use-app-git-focus");
    const { useGitStore } = await import("../model/git-store");
    const { emitNativeTestEvent } = await import("@/platform/native/testing");
    function Host() {
      useAppGitFocus();
      return null;
    }
    const report = (active: boolean, syncedAt: number | null = null) =>
      emitNativeTestEvent("git:sync-state", {
        projectPath: project,
        repository: project,
        active,
        background: false,
        report: null,
        error: null,
        syncedAt,
      });

    try {
      await dom.render(<Host />);
      await report(true);
      expect(useGitStore.getState().backendSyncing[project]).toBe(true);

      activeRootPath = nextProject;
      activeSpacePath = nextProject;
      await dom.render(<Host />);
      await report(false, 42);
      expect(useGitStore.getState().backendSyncing[project]).toBe(false);
      expect(useGitStore.getState().lastSynced[project]).toBe(42);

      await report(true);
      expect(useGitStore.getState().backendSyncing[project]).toBe(false);

      // Return before a later sync finishes. A second operation starts on
      // the same repository and the first completion must keep it busy.
      activeRootPath = project;
      activeSpacePath = project;
      await dom.render(<Host />);
      await report(true);
      activeRootPath = nextProject;
      activeSpacePath = nextProject;
      await dom.render(<Host />);
      activeRootPath = project;
      activeSpacePath = project;
      await dom.render(<Host />);
      await report(true);
      await report(false, 43);
      expect(useGitStore.getState().backendSyncing[project]).toBe(true);
      await report(false, 44);
      expect(useGitStore.getState().backendSyncing[project]).toBe(false);
      expect(useGitStore.getState().lastSynced[project]).toBe(44);
    } finally {
      await dom.render(null);
      useGitStore.getState().clear(project);
      activeRootPath = project;
      activeSpacePath = project;
      clearNativeMocks();
      await dom.dispose();
    }
  });
  test("remote authentication displays the executing host and storage before entry; SSH has no fields", async () => {
    const dom = await createTestDom();
    const { GitRemoteAuthDialog } = await import("./git-remote-auth-dialog");
    const m = await import("@/paraglide/messages.js");
    try {
      const challenge = {
        operation: "sync" as const,
        authMethod: "https" as const,
        remoteUrl: "https://example.test/repo",
        host: "example.test",
        repository: "repo",
        providerHint: null,
        detail: null,
      };
      await dom.render(
        <GitRemoteAuthDialog
          open
          inspection={{
            plan: {
              machineName: "fixture-machine",
              remoteUrl: challenge.remoteUrl,
              authMethod: "ssh",
              planId: null,
              storage: null,
            },
            save: async () => {
              throw new Error("must never save");
            },
            check: async () => {},
          }}
          challenge={challenge}
          saving={false}
          error={null}
          onOpenChange={() => {}}
          onSaveAndRetry={async () => {
            throw new Error("must never save credentials");
          }}
        />,
      );
      expect(dom.document.body.textContent).toContain(
        m.git_remote_auth_host_title({
          machine: "fixture-machine",
        }),
      );
      expect(dom.document.querySelector('input[name="password"]')).toBeNull();
      expect(dom.document.querySelector('button[type="submit"]')).toBeNull();
      await dom.render(
        <GitRemoteAuthDialog
          open
          inspection={{
            plan: {
              machineName: "fixture-machine",
              remoteUrl: challenge.remoteUrl,
              authMethod: "https",
              planId: "fixture",
              storage: {
                kind: "file",
                storagePath: "/fixture/private/.git-credentials",
              },
            },
            save: async () => {},
            check: async () => {},
          }}
          challenge={challenge}
          saving={false}
          error={null}
          onOpenChange={() => {}}
          onSaveAndRetry={async () => {}}
        />,
      );
      expect(dom.document.body.textContent).toContain(
        "/fixture/private/.git-credentials",
      );
      expect(
        dom.document.querySelector('input[name="password"]'),
      ).not.toBeNull();
    } finally {
      await dom.dispose();
    }
  });
  test("credential save waits for host plan, clears fields, checks unknown outcome without replay and resumes original intent", async () => {
    const dom = await createTestDom();
    const { GitRemoteAuthDialog } = await import("./git-remote-auth-dialog");
    const m = await import("@/paraglide/messages.js");
    const url = "https://fixture.invalid/repo.git";
    const target = {
      kind: "repository" as const,
      spacePath: "/original",
      remoteUrl: url,
    };
    const challenge = {
      operation: "sync" as const,
      authMethod: "https" as const,
      remoteUrl: url,
      host: "fixture.invalid",
      repository: "repo",
      providerHint: null,
      detail: null,
    };
    let allowPlan!: (plan: unknown) => void;
    let saved = 0,
      checked = 0,
      continued = 0;
    mockNativeIpc(async (command, args) => {
      if (command === "prepare_git_credentials")
        return new Promise((resolve) => {
          allowPlan = resolve;
        });
      if (command === "save_git_credentials") {
        saved++;
        expect((args as { target: unknown }).target).toEqual(target);
        throw { class: "operation_outcome_unknown" };
      }
      if (command === "check_git_credentials") {
        checked++;
        return "saved";
      }
      throw new Error(command);
    });
    try {
      await dom.render(
        <GitRemoteAuthDialog
          open
          target={target}
          challenge={challenge}
          saving={false}
          error={null}
          onOpenChange={() => {}}
          onSaveAndRetry={async () => {
            continued++;
          }}
        />,
      );
      expect(dom.document.querySelector('input[name="password"]')).toBeNull();
      await act(async () =>
        allowPlan({
          machineName: "host-machine",
          remoteUrl: url,
          planId: "fixture-plan",
          authMethod: "https",
          storage: { kind: "file", storagePath: "/host/.git-credentials" },
        }),
      );
      const token = dom.document.querySelector<HTMLInputElement>(
        'input[name="password"]',
      )!;
      expect(dom.document.body.textContent).toContain("/host/.git-credentials");
      token.value = "synthetic-token";
      dom.document.querySelector<HTMLInputElement>(
        'input[name="username"]',
      )!.value = "fixture";
      await act(async () =>
        dom.document
          .querySelector("form")!
          .dispatchEvent(
            new window.Event("submit", { bubbles: true, cancelable: true }),
          ),
      );
      expect(saved).toBe(1);
      expect(continued).toBe(0);
      expect(token.value).toBe("");
      expect(dom.document.querySelector('input[name="password"]')).toBeNull();
      const button = Array.from(dom.document.querySelectorAll("button")).find(
        (b) => b.textContent === m.git_remote_auth_check_outcome(),
      )!;
      await act(async () => button.click());
      expect(checked).toBe(1);
      expect(saved).toBe(1);
      expect(continued).toBe(1);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
  test("an accepted save cannot continue after local opening retirement or unmount", async () => {
    const dom = await createTestDom();
    const { GitRemoteAuthDialog } = await import("./git-remote-auth-dialog");
    const url = "https://fixture.invalid/repo.git";
    const target = {
      kind: "repository" as const,
      spacePath: "/original",
      remoteUrl: url,
    };
    const challenge = {
      operation: "sync" as const,
      authMethod: "https" as const,
      remoteUrl: url,
      host: "fixture.invalid",
      repository: "repo",
      providerHint: null,
      detail: null,
    };
    let complete!: () => void;
    let continued = 0;
    mockNativeIpc(async (command) => {
      if (command === "prepare_git_credentials")
        return {
          machineName: "fixture",
          remoteUrl: url,
          planId: "fixture-plan",
          authMethod: "https",
          storage: { kind: "configured_helper" },
        };
      if (command === "save_git_credentials")
        return new Promise<void>((resolve) => {
          complete = resolve;
        });
      throw new Error(command);
    });
    async function launch() {
      await dom.render(
        <GitRemoteAuthDialog
          open
          target={target}
          challenge={challenge}
          saving={false}
          error={null}
          onOpenChange={() => {}}
          onSaveAndRetry={async () => {
            continued++;
          }}
        />,
      );
      dom.document.querySelector<HTMLInputElement>(
        'input[name="password"]',
      )!.value = "synthetic-token";
      dom.document.querySelector<HTMLInputElement>(
        'input[name="username"]',
      )!.value = "fixture";
      await act(async () =>
        dom.document
          .querySelector("form")!
          .dispatchEvent(
            new window.Event("submit", { bubbles: true, cancelable: true }),
          ),
      );
    }
    try {
      await launch();
      openingEpoch++;
      await act(async () => complete());
      expect(continued).toBe(0);
      await dom.render(null);
      await launch();
      await dom.render(null);
      await act(async () => complete());
      expect(continued).toBe(0);
    } finally {
      clearNativeMocks();
      await dom.dispose();
    }
  });
}
