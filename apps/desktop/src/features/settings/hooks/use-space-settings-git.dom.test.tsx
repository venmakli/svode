import { expect, test } from "bun:test";
import { act, useLayoutEffect } from "react";
import { createTestDom } from "@/shared/testing/dom";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";

// DF-289 R2: commits during a reload of the Git settings give one reload
// after it, not one per commit.
test("ten commits during a Git settings reload give one following reload", async () => {
  const dom = await createTestDom();
  const path = "/project";
  const status = {
    branch: "main",
    ahead: 0,
    behind: 0,
    files: [],
    hasStaged: false,
    hasUnstaged: false,
    hasConflicts: false,
  };
  let reads = 0;
  let hold = false;
  const held: Array<() => void> = [];
  mockNativeIpc(
    (command) => {
      if (command === "git_get_user_policy") return { autoSync: false };
      if (command === "git_status") return status;
      if (command === "git_get_remote") {
        reads++;
        const remote = "https://example.test/repo.git";
        if (!hold) return remote;
        return new Promise((resolve) => held.push(() => resolve(remote)));
      }
      throw new Error(`Unexpected command: ${command}`);
    },
    { shouldMockEvents: true },
  );
  const { useSpaceSettingsGit } = await import("./use-space-settings-git");
  const { emitNativeTestEvent: emit } =
    await import("@/platform/native/testing");
  function Harness() {
    useSpaceSettingsGit({
      open: true,
      spacePath: path,
      activeRootPath: path,
      isRoot: true,
      spaces: [],
    });
    return null;
  }
  const settle = () =>
    act(async () => {
      for (let turn = 0; turn < 5; turn++)
        await new Promise((resolve) => setTimeout(resolve, 0));
    });
  const commit = () =>
    act(async () => {
      await emit("git:committed", { spacePath: path, repoPath: path });
    });
  try {
    await dom.render(<Harness />);
    await settle();
    expect(reads).toBe(1);

    hold = true;
    for (let index = 0; index < 10; index++) await commit();
    await settle();
    expect(reads).toBe(2);
    await act(async () => held.splice(0).forEach((resolve) => resolve()));
    await settle();
    expect(reads).toBe(3);
    await act(async () => held.splice(0).forEach((resolve) => resolve()));
    await settle();
    expect(reads).toBe(3);
  } finally {
    held.splice(0).forEach((resolve) => resolve());
    await dom.render(null);
    clearNativeMocks();
    await dom.dispose();
  }
});

// DF-322 R1: content commits include structural and system commits. A stored
// combination with them off shows as on and is written normalized on the
// next save; turning content commits on writes all three, turning them off
// leaves the other two on and editable.
test("Git automation switches write the effective policy", async () => {
  const dom = await createTestDom();
  const path = "/project";
  const writes: unknown[] = [];
  mockNativeIpc(
    (command, args) => {
      if (command === "git_get_user_policy") {
        return {
          autoCommitContent: true,
          autoCommitStructural: false,
          autoCommitSystem: false,
          autoSync: false,
        };
      }
      if (command === "git_set_user_policy") {
        writes.push((args as { policy: unknown }).policy);
        return null;
      }
      if (command === "git_status") {
        return {
          branch: "main",
          ahead: 0,
          behind: 0,
          files: [],
          hasStaged: false,
          hasUnstaged: false,
          hasConflicts: false,
        };
      }
      if (command === "git_get_remote") return "https://example.test/repo.git";
      throw new Error(`Unexpected command: ${command}`);
    },
    { shouldMockEvents: true },
  );
  const { useSpaceSettingsGit } = await import("./use-space-settings-git");
  let git: ReturnType<typeof useSpaceSettingsGit> | null = null;
  function Harness() {
    const value = useSpaceSettingsGit({
      open: true,
      spacePath: path,
      activeRootPath: path,
      isRoot: true,
      spaces: [],
    });
    useLayoutEffect(() => {
      git = value;
    });
    return null;
  }
  const settle = () =>
    act(async () => {
      for (let turn = 0; turn < 5; turn++)
        await new Promise((resolve) => setTimeout(resolve, 0));
    });
  const change = (
    field: Parameters<
      ReturnType<typeof useSpaceSettingsGit>["handlePolicyChange"]
    >[0],
    value: boolean,
  ) =>
    act(async () => {
      await git!.handlePolicyChange(field, value);
    });
  const policy = (
    content: boolean,
    structural: boolean,
    system: boolean,
    sync: boolean,
  ) => ({
    autoCommitContent: content,
    autoCommitStructural: structural,
    autoCommitSystem: system,
    autoSync: sync,
  });
  const shown = () => {
    const current = git!;
    return policy(
      current.autoCommitContent,
      current.autoCommitStructural,
      current.autoCommitSystem,
      current.autoSync,
    );
  };
  try {
    await dom.render(<Harness />);
    await settle();
    expect(git!.loaded).toBe(true);
    expect(shown()).toEqual(policy(true, true, true, false));
    expect(git!.preset).toBe("custom");
    expect(writes).toEqual([]);

    // The next save writes the stored combination normalized.
    await change("autoSync", true);
    expect(writes.at(-1)).toEqual(policy(true, true, true, true));

    // Content off: structural and system stay on and can change again.
    await change("autoCommitContent", false);
    expect(writes.at(-1)).toEqual(policy(false, true, true, true));
    await change("autoCommitStructural", false);
    await change("autoCommitSystem", false);
    expect(writes.at(-1)).toEqual(policy(false, false, false, true));

    // Content on writes all three flags on.
    await change("autoCommitContent", true);
    expect(writes.at(-1)).toEqual(policy(true, true, true, true));
    expect(shown()).toEqual(policy(true, true, true, true));
    expect(writes.length).toBe(5);
  } finally {
    await dom.render(null);
    clearNativeMocks();
    await dom.dispose();
  }
});

test("remote settings read the issued submodule folder and unknown edits before retry", async () => {
  const dom = await createTestDom();
  const { setActiveCopySession } =
    await import("@/platform/runtime/copy-address");
  setActiveCopySession(17);
  const project = 'svode-remote:["machine","project"]';
  const child = 'svode-remote:["machine","project","space","child-id"]';
  const calls: string[] = [];
  let remoteUrl = "https://example.test/old";
  let readbackUnavailable = false;
  let actualPolicy = {
    autoSync: false,
    autoCommitStructural: false,
    autoCommitContent: false,
    autoCommitSystem: false,
  };
  mockNativeIpc(
    (command, args) => {
      calls.push(command);
      if (command === "get_space_git_type") return "submodule";
      if (command === "git_get_submodule_url") {
        expect((args as { spaceFolder: string }).spaceFolder).toBe(
          "nested/child",
        );
        return "https://example.test/child";
      }
      if (command === "git_get_remote") {
        if (readbackUnavailable) {
          readbackUnavailable = false;
          throw { class: "runtime_unavailable" };
        }
        return remoteUrl;
      }
      if (command === "git_status")
        return { branch: "main", files: [], ahead: 0, behind: 0 };
      if (command === "git_get_user_policy") return actualPolicy;
      if (command === "git_set_remote") {
        remoteUrl = (args as { url: string }).url;
        readbackUnavailable = true;
        throw { class: "operation_outcome_unknown" };
      }
      if (command === "git_set_user_policy") {
        actualPolicy = (args as { policy: typeof actualPolicy }).policy;
        throw { class: "operation_outcome_unknown" };
      }
      throw new Error(command);
    },
    { shouldMockEvents: true },
  );
  const { useSpaceSettingsGit } = await import("./use-space-settings-git");
  let git: ReturnType<typeof useSpaceSettingsGit> | null = null;
  function Harness() {
    const value = useSpaceSettingsGit({
      open: true,
      spacePath: child,
      activeRootPath: project,
      isRoot: false,
      spaces: [{ id: child, path: child, relativePath: "nested/child" }],
    });
    useLayoutEffect(() => {
      git = value;
    });
    return null;
  }
  const settle = () =>
    act(async () => {
      for (let turn = 0; turn < 5; turn++)
        await new Promise((resolve) => setTimeout(resolve, 0));
    });
  try {
    await dom.render(<Harness />);
    await settle();
    expect(git!.submoduleUrl).toBe("https://example.test/child");
    calls.length = 0;
    await act(async () => git!.setRemoteUrl("https://example.test/new"));
    await act(async () => git!.handleRemoteBlur());
    await act(async () => git!.confirmPendingRemote());
    // First readback could not reconnect: keep draft and last known value.
    expect(git!.remoteUrl).toBe("https://example.test/new");
    expect(git!.savedRemoteUrl).toBe("https://example.test/old");
    expect(calls.filter((name) => name === "git_set_remote")).toHaveLength(1);
    expect(calls).toContain("git_get_remote");
    // Repeating the UI action checks host state only, never sends another write.
    await act(async () => git!.handleRemoteBlur());
    await act(async () => git!.confirmPendingRemote());
    expect(git!.savedRemoteUrl).toBe("https://example.test/new");
    expect(calls.filter((name) => name === "git_set_remote")).toHaveLength(1);
    calls.length = 0;
    await act(async () => git!.handlePolicyChange("autoSync", true));
    expect(git!.autoSync).toBe(true);
    expect(calls.filter((name) => name === "git_set_user_policy")).toHaveLength(
      1,
    );
    expect(calls).toContain("git_get_user_policy");
  } finally {
    await dom.render(null);
    setActiveCopySession(undefined);
    clearNativeMocks();
    await dom.dispose();
  }
});
