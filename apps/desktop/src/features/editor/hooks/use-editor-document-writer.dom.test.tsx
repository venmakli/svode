import { expect, test as bunTest } from "bun:test";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { act, useEffect } from "react";
import { MarkdownPlugin } from "@platejs/markdown";
import { NodeApi, type Descendant, type TElement } from "platejs";
import { createPlateEditor, type PlateEditor } from "platejs/react";
import { toast } from "sonner";
import {
  UnconfirmedPageBody,
  type Page,
  type PageSourceConflict,
} from "@/features/page";
import {
  gitSaveErrorDescription,
  gitSaveErrorFromError,
  useGitStore,
} from "@/features/git";
import {
  registerConflictNavigation,
  type ConflictFileTarget,
} from "@/features/git/app-shell";
import {
  refreshGitSpaceStatus,
  registerPageSaveOwner,
  type GitCommitRefusal,
  type GitSaveScope,
} from "@/features/git/editor";
import { clearNativeMocks, mockNativeIpc } from "@/platform/native/testing";
import { createTestDom } from "@/shared/testing/dom";
import {
  type AmbiguousConflictElement,
  ambiguousConflictFieldText,
  type ConflictElement,
  deserializeAmbiguousConflictText,
  isAmbiguousConflict,
} from "../conflict/parse-conflicts";
import { deserializeEditorMarkdownInsertion } from "../model/markdown-io";
import { loadProgrammaticEditorValue } from "../model/programmatic-editor-load";
import { useEditorStore } from "../model";
import { EditorKit } from "../plate/editor-kit";
import {
  useEditorDocumentWriter,
  type CommitFailurePresentation,
} from "./use-editor-document-writer";
import * as m from "@/paraglide/messages.js";

// Other test files replace `sonner` for the whole process, and these tests read
// the real toasts, so they run in a process of their own.
const ISOLATED = process.env.SVODE_EDITOR_WRITER_DOM === "1";
if (!ISOLATED) {
  bunTest(
    "editor document writer",
    () => {
      const child = spawnSync(
        process.execPath,
        ["test", "--timeout", "60000", fileURLToPath(import.meta.url)],
        {
          env: { ...process.env, SVODE_EDITOR_WRITER_DOM: "1" },
          encoding: "utf8",
        },
      );
      if (child.status !== 0) throw new Error(child.stdout + child.stderr);
      expect(child.status).toBe(0);
    },
    300000,
  );
}
const test = (ISOLATED ? bunTest : () => {}) as typeof bunTest;

const SPACE = "/space";

interface WriteCall {
  content: string;
  sourceVersion: string;
}

function page(path: string, body: string, version: string): Page {
  return {
    path,
    body,
    source_version: version,
    meta: { title: "Plan", icon: null, created: "", updated: "", extra: {} },
  };
}

async function harness(path: string, body: string, markerSize = 7) {
  const dom = await createTestDom();
  const disk = {
    body,
    version: "v1",
    readFails: false,
    beforeRead: null as (() => Promise<void>) | null,
    dirty: false,
    /** What the next commits fail with; the written file stays uncommitted. */
    commitError: null as unknown,
    /** What the next writes fail with. */
    writeError: null as unknown,
    /** Delays the first result after the owner accepted the body. */
    afterWrite: null as (() => Promise<void>) | null,
    /** Paths Git holds unresolved, in a merge or without an operation. */
    conflicted: [] as string[],
    /** A merge is in progress, so resolving its last path finishes it. */
    merging: true,
    /** The conflict kinds of paths Git holds unresolved; `page_text` if absent. */
    kinds: {} as Record<string, string>,
    /** What the next resolutions fail with, as the backend refuses them. */
    resolveError: null as unknown,
    /** The file is gone: reads fail as the backend reports a missing file. */
    missing: false,
    /** The host holds writes, as a Page whose file is gone does. */
    held: false,
  };
  const resolves: string[][] = [];
  /** Errors the Page was handed to block saving, as `recoverSourceWriteError`. */
  const writeBlocks: unknown[] = [];
  const writes: WriteCall[] = [];
  const writeAttempts: WriteCall[] = [];
  const commits: { command: string; paths: string[] }[] = [];
  const versionChoices: string[] = [];
  const markerSizeReads: string[] = [];
  const baseReads: { content: unknown; markerSize: unknown }[] = [];
  const conflicts: (PageSourceConflict | null)[] = [];
  let reads = 0;
  mockNativeIpc((command, args) => {
    const input = args as Record<string, string>;
    if (command === "check_outcome") {
      const check = args as {
        operation: string;
        params: WriteCall & { path: string; space: string };
      };
      expect(check.operation).toBe("write_page_body");
      expect(check.params.path).toBe(path);
      expect(check.params.space).toBe(SPACE);
      reads++;
      if (disk.readFails || disk.missing) throw new Error("Read unavailable");
      if (
        check.params.content !== disk.body ||
        check.params.sourceVersion === disk.version
      )
        return { status: "unknown" };
      return { status: "completed", value: { source_version: disk.version } };
    }
    if (command === "read_page") {
      reads += 1;
      if (disk.missing) throw `File not found: ${path}`;
      if (disk.readFails) throw new Error("Synthetic read failure");
      if (disk.beforeRead)
        return disk
          .beforeRead()
          .then(() => page(path, disk.body, disk.version));
      return page(path, disk.body, disk.version);
    }
    if (command.startsWith("git_commit_")) {
      commits.push({
        command,
        paths: (args as { filePaths?: string[]; filePath?: string })
          .filePaths ?? [input.filePath],
      });
      if (disk.commitError) {
        disk.dirty = true;
        throw disk.commitError;
      }
      disk.dirty = false;
      return { files: [] };
    }
    if (command === "write_page_body") {
      writeAttempts.push({
        content: input.content,
        sourceVersion: input.sourceVersion,
      });
      if (disk.writeError) throw disk.writeError;
      if (input.sourceVersion !== disk.version) throw { kind: "source_stale" };
      writes.push({
        content: input.content,
        sourceVersion: input.sourceVersion,
      });
      // The core keeps the frontmatter bytes and writes the body as sent.
      disk.body = input.content;
      disk.version = `v${writes.length + 1}`;
      if (disk.afterWrite) {
        const recover = disk.afterWrite;
        disk.afterWrite = null;
        const version = disk.version;
        return recover().then(() => ({
          write_nonce: "",
          source_version: version,
        }));
      }
      return { write_nonce: `n${writes.length}`, source_version: disk.version };
    }
    if (command === "git_resolve_continue") {
      const paths = (args as { paths: string[] }).paths;
      resolves.push(paths);
      if (disk.resolveError) throw disk.resolveError;
      disk.conflicted = disk.conflicted.filter((file) => !paths.includes(file));
      if (disk.conflicted.length)
        return { type: "conflict", files: [...disk.conflicted] };
      return disk.merging ? { type: "success" } : { type: "resolved" };
    }
    if (command === "git_conflict_kinds")
      return disk.conflicted.map((file) => ({
        path: file,
        kind: disk.kinds[file] ?? "page_text",
      }));
    if (command === "git_status" && disk.conflicted.length)
      return {
        branch: "main",
        ahead: 0,
        behind: 0,
        hasStaged: true,
        hasUnstaged: false,
        hasConflicts: true,
        tracking: null,
        files: disk.conflicted.map((file) => ({
          path: file,
          state: "conflict",
        })),
        totalFiles: disk.conflicted.length,
        omittedFiles: 0,
      };
    if (command === "git_status")
      return { files: disk.dirty ? [{ path, state: "modified" }] : [] };
    if (command === "git_conflict_marker_size") {
      markerSizeReads.push(input.path);
      return markerSize;
    }
    if (command === "git_page_conflict_bases") {
      baseReads.push({ content: input.content, markerSize: input.markerSize });
      return ["Status: draft"];
    }
    return null;
  });

  const editor = createPlateEditor({ plugins: EditorKit });
  const ref = <T,>(current: T) => ({ current });
  const debounceTimerRef = ref<ReturnType<typeof setTimeout> | null>(null);
  const writerRef = ref<ReturnType<typeof useEditorDocumentWriter> | null>(
    null,
  );
  const noop = () => {};
  const refs = {
    bufferTimerRef: ref<ReturnType<typeof setTimeout> | null>(null),
    currentCacheKeyRef: ref<string | null>(`${SPACE}\0${path}`),
    currentPathRef: ref<string | null>(path),
    descriptionRef: ref(""),
    iconRef: ref<string | null>(null),
    isDebouncePendingRef: ref(false),
    isLoadingRef: ref(false),
    ownNoncesRef: ref(new Set<string>()),
    titleRef: ref("Plan"),
  };

  function Writer() {
    const writer = useEditorDocumentWriter({
      ...refs,
      activeWsId: null,
      cancelDebounce: () => {
        if (debounceTimerRef.current) clearTimeout(debounceTimerRef.current);
        debounceTimerRef.current = null;
      },
      clearUnsaved: useEditorStore.getState().clearUnsaved,
      currentDocument: path,
      debounceTimerRef,
      editor,
      loadEditorValue: (value: Descendant[]) =>
        loadProgrammaticEditorValue(editor, value),
      onSourcePageLoaded: noop,
      onSourceMetadata: noop,
      onSourceConflict: (conflict) => conflicts.push(conflict),
      patchPageTreeMeta: noop,
      projectPath: null,
      saveScopeTree: [],
      spacePath: SPACE,
      readOnly: false,
      onWriteAccessError: async (error) => {
        writeBlocks.push(error);
        return true;
      },
      saveFailureShown: () => writeBlocks.length > 0,
      writesHeld: () => disk.held,
    });
    useEffect(() => {
      writerRef.current = writer;
    });
    const { handleSave, handleSaveAll, hasSourceConflict } = writer;
    // The owner the Page session registers for the commits of this window.
    useEffect(
      () =>
        registerPageSaveOwner(SPACE, path, {
          save: handleSave,
          saveAll: handleSaveAll,
          sourceConflict: () =>
            hasSourceConflict()
              ? {
                  title: "Plan",
                  chooseVersion: () => versionChoices.push(path),
                }
              : null,
        }),
      [handleSave, handleSaveAll, hasSourceConflict],
    );
    return null;
  }

  await dom.render(<Writer />);
  // Loads the source the way discarding a draft does: editor value and baseline.
  await act(() => writerRef.current!.discardPendingSource());

  const commit = async (
    run: (
      writer: ReturnType<typeof useEditorDocumentWriter>,
    ) => Promise<GitCommitRefusal | null>,
  ) => {
    let refusal: GitCommitRefusal | null = null;
    await act(async () => {
      refusal = await run(writerRef.current!);
    });
    return refusal as GitCommitRefusal | null;
  };

  return {
    editor,
    writer: () => writerRef.current!,
    writes,
    writeAttempts,
    commits,
    resolves,
    conflicts,
    versionChoices,
    disk,
    writeBlocks,
    markerSizeReads,
    baseReads,
    reads: () => reads,
    /** Marks the edited value as a draft whose autosave is not due yet. */
    holdDraft: () => {
      debounceTimerRef.current = setTimeout(noop, 60_000);
    },
    /** Saves the edited value as autosave does once its debounce is due. */
    save: async () => {
      debounceTimerRef.current = setTimeout(noop, 60_000);
      await act(() => writerRef.current!.flushPendingSource());
    },
    reconcile: () =>
      act(() => writerRef.current!.reconcileExternalChange(path)),
    /** Git holds `paths` unresolved, as the Space status reads it. */
    conflict: async (
      paths: string[],
      merging = true,
      kinds: Record<string, string> = {},
    ) => {
      disk.conflicted = paths;
      disk.merging = merging;
      disk.kinds = kinds;
      await act(() => refreshGitSpaceStatus(SPACE));
    },
    /** The commit "Changes" sends to the Page, or ⌘S with `"notify"`. */
    commitPage: (commitFailure?: CommitFailurePresentation) =>
      commit((writer) => writer.handleSave(commitFailure)),
    /** The area commit "Changes" sends to its owner, or ⇧⌘S with `"notify"`. */
    commitArea: (
      scope?: GitSaveScope,
      commitFailure?: CommitFailurePresentation,
    ) => commit((writer) => writer.handleSaveAll(scope, commitFailure)),
    cleanup: async () => {
      useGitStore.getState().clear(SPACE);
      clearNativeMocks();
      await dom.dispose();
    },
  };
}

function appendToBlock(editor: PlateEditor, text: string, suffix: string) {
  const index = editor.children.findIndex(
    (node) => NodeApi.string(node) === text,
  );
  expect(index === -1).toBe(false);
  editor.tf.insertText(suffix, { at: editor.api.end([index]) });
}

for (const recovery of ["confirmed", "unknown", "new edit"] as const) {
  test(`reconnect flush while an autosave is in flight: ${recovery}`, async () => {
    const path = `pages/reconnect-${recovery}.md`;
    const view = await harness(path, "Diary\n");
    const accepted = Promise.withResolvers<void>();
    const reply = Promise.withResolvers<void>();
    view.disk.afterWrite = () => {
      accepted.resolve();
      return reply.promise;
    };
    try {
      await act(async () => {
        appendToBlock(view.editor, "Diary", " edited");
        useEditorStore.getState().markUnsaved(SPACE, path);
        view.writer().scheduleAutoSave();
        await accepted.promise;
        // A reconnect makes the Page read-only and flushes its registered writer.
        const flush = view.writer().flushPendingSource();
        if (recovery === "new edit") {
          appendToBlock(view.editor, "Diary edited", " again");
          useEditorStore.getState().markUnsaved(SPACE, path);
          view.writer().scheduleAutoSave();
        }
        if (recovery === "unknown")
          reply.reject({ class: "operation_outcome_unknown" });
        else reply.resolve();
        await flush;
        await view.writer().flushPendingSource();
      });
      const expected = [{ sourceVersion: "v1", content: "Diary edited\n" }];
      if (recovery === "new edit") {
        expected.push({ sourceVersion: "v2", content: "Diary edited again\n" });
      }
      expect(view.writeAttempts).toEqual(expected);
      expect(useEditorStore.getState().hasUnsaved(SPACE, path)).toBe(
        recovery === "unknown",
      );
      expect(view.writeBlocks.length).toBe(recovery === "unknown" ? 1 : 0);
      if (recovery === "unknown") {
        const unknown = view.writeBlocks[0];
        if (!(unknown instanceof UnconfirmedPageBody))
          throw new Error("Expected an unconfirmed body");
        const readsBefore = view.reads();
        view.disk.version = "v1";
        expect(await unknown.check()).toBe(false);
        view.disk.version = "v-other";
        view.disk.body = "Changed elsewhere\n";
        await view.reconcile();
        expect(view.conflicts.filter(Boolean)).toEqual([]);
        expect(await unknown.check()).toBe(false);
        expect(useEditorStore.getState().hasUnsaved(SPACE, path)).toBe(true);
        view.disk.body = "Diary edited\n";
        expect(await unknown.check()).toBe(true);
        expect(useEditorStore.getState().hasUnsaved(SPACE, path)).toBe(false);
        expect(view.reads()).toBe(readsBefore + 3);
        expect(view.writeAttempts).toEqual(expected);
      }
    } finally {
      useEditorStore.getState().clearUnsaved(SPACE, path);
      await view.cleanup();
    }
  });
}

test("a confirmed read resumes autosave for a newer draft from the recovered version", async () => {
  const path = "pages/newer-draft.md";
  const view = await harness(path, "Diary\n");
  try {
    view.disk.afterWrite = async () => {
      throw { class: "operation_outcome_unknown" };
    };
    appendToBlock(view.editor, "Diary", " first");
    useEditorStore.getState().markUnsaved(SPACE, path);
    await view.save();
    const outcome = view.writeBlocks[0];
    if (!(outcome instanceof UnconfirmedPageBody))
      throw new Error("Expected an unknown body");
    appendToBlock(view.editor, "Diary first", " second");
    useEditorStore.getState().markUnsaved(SPACE, path);
    view.writer().scheduleAutoSave();
    await act(async () => {
      await view.writer().flushPendingSource();
    });
    expect(view.writeAttempts).toHaveLength(1);
    expect(await outcome.check()).toBe(true);
    expect(view.writeAttempts).toHaveLength(1);
    expect(useEditorStore.getState().hasUnsaved(SPACE, path)).toBe(true);
    const edited = Promise.withResolvers<void>();
    view.disk.afterWrite = async () => edited.resolve();
    await act(async () => {
      await edited.promise;
      await view.writer().flushPendingSource();
    });
    expect(view.writeAttempts).toEqual([
      { sourceVersion: "v1", content: "Diary first\n" },
      { sourceVersion: "v2", content: "Diary first second\n" },
    ]);
    expect(useEditorStore.getState().hasUnsaved(SPACE, path)).toBe(false);
    const reads = view.reads();
    expect(await outcome.check()).toBe(false);
    expect(view.reads()).toBe(reads);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

test("a late outcome check cannot revive a dropped draft", async () => {
  const path = "pages/dropped.md";
  const view = await harness(path, "Diary\n");
  try {
    view.disk.afterWrite = async () => {
      throw { class: "operation_outcome_unknown" };
    };
    appendToBlock(view.editor, "Diary", " edited");
    useEditorStore.getState().markUnsaved(SPACE, path);
    await view.save();
    const outcome = view.writeBlocks[0];
    if (!(outcome instanceof UnconfirmedPageBody))
      throw new Error("Expected an unknown body");
    const release = Promise.withResolvers<void>();
    view.disk.beforeRead = () => release.promise;
    const check = outcome.check();
    await act(() => view.writer().dropPendingSource());
    release.resolve();
    expect(await check).toBe(false);
    const reads = view.reads();
    expect(await outcome.check()).toBe(false);
    expect(view.reads()).toBe(reads);
    expect(view.writer().hasPendingSource()).toBe(false);
    expect(view.writeAttempts).toHaveLength(1);
  } finally {
    await view.cleanup();
  }
});

function serialized(editor: PlateEditor) {
  return editor.getApi(MarkdownPlugin).markdown.serialize();
}

/** `markdown` with the line endings a save of `sourceBody` writes (DF-250 R2). */
function inSourceStyle(sourceBody: string, markdown: string) {
  return /\r?\n/.exec(sourceBody)?.[0] === "\r\n"
    ? markdown.replaceAll("\n", "\r\n")
    : markdown;
}

const sources = [
  {
    name: "one LF blank line",
    body: "\nStatus: ok\n\nMiddle\n\nMore\n",
    leading: "\n",
  },
  {
    name: "two blank lines",
    body: "\n\nStatus: ok\n\nMiddle\n\nMore\n",
    leading: "\n\n",
  },
  {
    name: "CRLF blank line",
    body: "\r\nStatus: ok\r\n\r\nMiddle\r\n\r\nMore\r\n",
    leading: "\r\n",
  },
  {
    name: "blank lines holding spaces",
    body: "  \n\t\nStatus: ok\n\nMiddle\n\nMore\n",
    leading: "  \n\t\n",
  },
  {
    name: "no blank line",
    body: "Status: ok\n\nMiddle\n\nMore\n",
    leading: "",
  },
  {
    name: "Page without frontmatter starting with a blank line",
    body: "\n# Notes\n\nMiddle\n\nMore\n",
    leading: "\n",
  },
];

for (const source of sources) {
  test(`save keeps the leading blank lines of the body: ${source.name}`, async () => {
    const path = `pages/${source.name.replaceAll(" ", "-")}.md`;
    const view = await harness(path, source.body);
    try {
      appendToBlock(view.editor, "Middle", " edited");
      await view.save();
      expect(view.writes.length).toBe(1);
      const first = view.writes[0].content;
      const saved = (editor: PlateEditor) =>
        inSourceStyle(source.body, serialized(editor));
      expect(first.slice(0, source.leading.length)).toBe(source.leading);
      expect(first.slice(source.leading.length)).toBe(saved(view.editor));
      expect(first.includes("Middle edited")).toBe(true);
      expect(/^[ \t]*\r?\n/.test(first.slice(source.leading.length))).toBe(
        false,
      );

      appendToBlock(view.editor, "More", " again");
      await view.save();
      expect(view.writes.length).toBe(2);
      expect(view.writes[1].sourceVersion).toBe("v2");
      expect(view.writes[1].content).toBe(
        source.leading + saved(view.editor),
      );

      // The reread source is the written baseline: nothing to reconcile.
      const readsBefore = view.reads();
      await view.reconcile();
      expect(view.reads()).toBe(readsBefore + 1);
      expect(view.disk.version).toBe("v3");

      // A metadata change under the editor keeps the body: the stale write
      // rebases onto it instead of opening a conflict.
      view.disk.version = "v3-meta";
      appendToBlock(view.editor, "Middle edited", "!");
      await view.save();
      expect(view.writes.length).toBe(3);
      expect(view.writes[2].sourceVersion).toBe("v3-meta");
      expect(view.writes[2].content).toBe(
        source.leading + saved(view.editor),
      );
      expect(view.conflicts.filter(Boolean)).toEqual([]);
    } finally {
      await view.cleanup();
    }
  });
}

test("save of text typed into an empty body adds no blank line", async () => {
  const path = "pages/empty.md";
  const view = await harness(path, "");
  try {
    view.editor.tf.insertText("Typed", { at: view.editor.api.start([0]) });
    await view.save();
    expect(view.writes.map((write) => write.content)).toEqual(["Typed\n"]);
  } finally {
    await view.cleanup();
  }
});

const crlf = (text: string) => text.replaceAll("\n", "\r\n");

/** A CRLF body with the blocks whose text is not split at LF only by Plate. */
const CRLF_BODY = crlf(
  [
    "",
    "# Plan",
    "",
    "line one",
    "line two",
    "",
    "<!-- note",
    "second line -->",
    "",
    "```js",
    "const a = 1;",
    "",
    "const b = 2;",
    "```",
    "",
    "> q1",
    "> q2",
    "",
    "- a",
    "  b",
    "",
    "Middle",
    "",
  ].join("\n"),
);

test("save of a CRLF body writes every line ending as CRLF and changes only the edited line", async () => {
  const path = "pages/crlf.md";
  const view = await harness(path, CRLF_BODY);
  try {
    appendToBlock(view.editor, "Middle", " edited");
    await view.save();
    expect(view.writes.map((write) => write.content)).toEqual([
      CRLF_BODY.replace("Middle", "Middle edited"),
    ]);

    // The second save is stable and edits from the written baseline.
    appendToBlock(view.editor, "Middle edited", " again");
    await view.save();
    expect(view.writes[1]).toEqual({
      content: CRLF_BODY.replace("Middle", "Middle edited again"),
      sourceVersion: "v2",
    });

    // The reread source is the written baseline: nothing to reconcile.
    await view.reconcile();
    expect(view.writes.length).toBe(2);
    expect(view.conflicts.filter(Boolean)).toEqual([]);

    // A metadata change under the editor keeps the body: the stale write
    // rebases onto it instead of opening a conflict.
    view.disk.version = "v3-meta";
    appendToBlock(view.editor, "Middle edited again", "!");
    await view.save();
    expect(view.writes[2]).toEqual({
      content: CRLF_BODY.replace("Middle", "Middle edited again!"),
      sourceVersion: "v3-meta",
    });
    expect(view.conflicts.filter(Boolean)).toEqual([]);
  } finally {
    await view.cleanup();
  }
});

const mixedSources = [
  {
    name: "CRLF first",
    body: "Status: ok\r\n\r\nMiddle\n\nMore\n",
    written: "Status: ok\r\n\r\nMiddle edited\r\n\r\nMore\r\n",
  },
  {
    name: "LF first",
    body: "Status: ok\n\nMiddle\r\n\r\nMore\r\n",
    written: "Status: ok\n\nMiddle edited\n\nMore\n",
  },
  {
    name: "LF first blank line before CRLF",
    body: "\n\r\nStatus: ok\r\n\r\nMiddle\r\n",
    written: "\n\nStatus: ok\n\nMiddle edited\n",
  },
  {
    name: "no line ending",
    body: "Middle",
    written: "Middle edited\n",
  },
];

for (const source of mixedSources) {
  test(`save writes the line endings of the first one of the body: ${source.name}`, async () => {
    const path = "pages/mixed.md";
    const view = await harness(path, source.body);
    try {
      appendToBlock(view.editor, "Middle", " edited");
      await view.save();
      expect(view.writes.map((write) => write.content)).toEqual([
        source.written,
      ]);

      // The written body is the baseline: the next save edits from it.
      appendToBlock(view.editor, "Middle edited", "!");
      await view.save();
      expect(view.writes[1]).toEqual({
        content: source.written.replace("Middle edited", "Middle edited!"),
        sourceVersion: "v2",
      });
      await view.reconcile();
      expect(view.writes.length).toBe(2);
      expect(view.conflicts.filter(Boolean)).toEqual([]);
    } finally {
      await view.cleanup();
    }
  });
}

test("a draft written over a changed source keeps the CRLF line endings it was edited from", async () => {
  const path = "pages/crlf-draft.md";
  const view = await harness(path, "Status: ok\r\n\r\nMiddle\r\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    view.holdDraft();
    view.disk.body = "Status: changed\n";
    view.disk.version = "v-external";
    await view.reconcile();
    const conflict = view.conflicts.at(-1);
    expect(conflict?.status).toBe("ready");

    await act(async () => {
      conflict!.writeDraft();
      for (let turn = 0; turn < 20 && view.writes.length === 0; turn++)
        await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(view.writes).toEqual([
      {
        content: "Status: ok\r\n\r\nMiddle edited\r\n",
        sourceVersion: "v-external",
      },
    ]);
  } finally {
    await view.cleanup();
  }
});

function deleteAll(editor: PlateEditor) {
  editor.tf.select([]);
  editor.tf.deleteFragment();
}

for (const leading of ["", "\n", "\r\n"]) {
  test(`save after deleting all text writes only the leading blank lines ${JSON.stringify(leading)}`, async () => {
    const path = "pages/cleared.md";
    const view = await harness(path, `${leading}Status: ok\n\nMore\n`);
    try {
      deleteAll(view.editor);
      await view.save();
      expect(view.writes.map((write) => write.content)).toEqual([leading]);

      // The reread source is the written baseline: nothing to reconcile.
      await view.reconcile();
      expect(view.conflicts.filter(Boolean)).toEqual([]);
      expect(view.writes.length).toBe(1);

      view.editor.tf.insertText("Typed", { at: view.editor.api.start([0]) });
      await view.save();
      deleteAll(view.editor);
      await view.save();
      expect(view.writes.map((write) => write.content)).toEqual([
        leading,
        `${leading}Typed${leading === "\r\n" ? "\r\n" : "\n"}`,
        leading,
      ]);
    } finally {
      await view.cleanup();
    }
  });
}

test("a body of one U+200B paragraph opens empty and is not written without an edit", async () => {
  const path = "pages/zwsp.md";
  const view = await harness(path, "​\n");
  try {
    expect(view.editor.children.length).toBe(1);
    expect(NodeApi.string(view.editor.children[0])).toBe("");
    // The reread source matches the baseline and nothing was edited.
    await view.reconcile();
    expect(view.writes).toEqual([]);

    view.editor.tf.insertText("Typed", { at: view.editor.api.start([0]) });
    await view.save();
    deleteAll(view.editor);
    await view.save();
    expect(view.writes.map((write) => write.content)).toEqual(["Typed\n", ""]);
  } finally {
    await view.cleanup();
  }
});

test("a draft written over a changed source keeps the leading blank lines it was edited from", async () => {
  const path = "pages/conflict.md";
  const view = await harness(path, "\nStatus: ok\n\nMiddle\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    view.holdDraft();
    view.disk.body = "Status: changed\n";
    view.disk.version = "v-external";
    await view.reconcile();
    const conflict = view.conflicts.at(-1);
    expect(conflict?.status).toBe("ready");

    await act(async () => {
      conflict!.writeDraft();
      for (let turn = 0; turn < 20 && view.writes.length === 0; turn++)
        await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(view.writes).toEqual([
      {
        content: "\n" + serialized(view.editor),
        sourceVersion: "v-external",
      },
    ]);
    expect(view.conflicts.at(-1)).toBeNull();
  } finally {
    await view.cleanup();
  }
});

test("a reloaded CRLF source parses blocks with the marker size of its path and blocks the save until a side is chosen", async () => {
  const path = "pages/crlf-conflict.md";
  const view = await harness(path, "Plain\r\n\r\nText\r\n", 10);
  try {
    // A body without a line opening a block does not ask Git.
    expect(view.markerSizeReads).toEqual([]);

    view.disk.body = [
      "# Plan",
      "",
      "<<<<<<<<<< HEAD",
      "Status: local edit",
      "=======",
      "|||||||||| base",
      "Status: draft",
      "==========",
      "Status: remote edit",
      ">>>>>>>>>> other",
      "",
      "Footer",
      "",
    ].join("\r\n");
    view.disk.version = "v-merge";
    await view.reconcile();
    expect(view.markerSizeReads).toEqual([path]);
    const index = view.editor.children.findIndex(
      (node) => (node as TElement).type === "conflict",
    );
    const conflict = view.editor.children[index] as unknown as ConflictElement;
    expect([conflict.ours, conflict.theirs]).toEqual([
      "Status: local edit\r\n=======",
      "Status: remote edit",
    ]);
    // The reload reads the base of each block for the text it parses.
    expect(conflict.base).toBe("Status: draft");
    expect(view.baseReads).toEqual([
      { content: view.disk.body, markerSize: 10 },
    ]);

    await view.save();
    expect(view.writes).toEqual([]);

    // Accepting "theirs" the way the conflict block does.
    view.editor.tf.removeNodes({ at: [index] });
    view.editor.tf.insertNodes(
      deserializeEditorMarkdownInsertion(
        view.editor,
        conflict.theirs.trim() + "\n",
      ) as never,
      { at: [index] },
    );
    await view.save();
    // The CRLF source keeps its line endings (DF-250 R2).
    expect(view.writes.map((write) => write.content)).toEqual([
      "# Plan\r\n\r\nStatus: remote edit\r\n\r\nFooter\r\n",
    ]);
  } finally {
    await view.cleanup();
  }
});

/** Applies the field of the ambiguous place of the editor as the block does. */
function applyAmbiguous(
  editor: PlateEditor,
  edit: (text: string) => string = (text) => text,
) {
  const index = editor.children.findIndex(
    (node) => (node as TElement).type === "conflict",
  );
  const conflict = editor.children[
    index
  ] as unknown as AmbiguousConflictElement;
  expect(isAmbiguousConflict(conflict)).toBe(true);
  editor.tf.removeNodes({ at: [index] });
  editor.tf.insertNodes(
    deserializeAmbiguousConflictText(
      editor,
      edit(ambiguousConflictFieldText(conflict.ambiguous)),
      conflict.markerSize,
    ) as never,
    { at: [index] },
  );
}

test("an ambiguous place is neither written nor resolved until Apply, and its marker lines reopen as text paragraphs", async () => {
  const path = "pages/ambiguous-conflict.md";
  const view = await harness(path, "Plain\n");
  try {
    view.disk.body = [
      "# Plan",
      "",
      "<<<<<<< HEAD",
      "Heading",
      "=======",
      "",
      "local",
      "=======",
      "Status: remote edit",
      ">>>>>>> other",
      "",
      "Footer",
      "",
    ].join("\n");
    view.disk.version = "v-merge";
    await view.reconcile();
    await view.conflict([path, "pages/other.md"]);

    // While the field is open the place stays in the Page: an autosave
    // writes nothing and ⌘S asks to resolve the conflict in the Page, without
    // a file count and without the sync conflict message (DF-304 R2).
    await view.save();
    const blocked = await toastsResolving(() => view.commitPage("notify"));
    expect(blocked).toEqual([
      {
        type: "error",
        title: m.page_conflict_save_blocked(),
        description: undefined,
      },
    ]);
    expect(view.writes).toEqual([]);
    expect(view.resolves).toEqual([]);

    // Apply puts the text in the Page; the autosave writes it and resolves the path.
    applyAmbiguous(view.editor);
    await toastsResolving(() => view.save());
    const saved =
      "# Plan\n\nHeading\n\n\\=======\n\nlocal\n\n\\=======\n\nStatus: remote edit\n\nFooter\n";
    expect(view.writes.map((write) => write.content)).toEqual([saved]);
    expect(view.resolves).toEqual([[path]]);

    // Reopened from the file: an outside edit after the save reloads it.
    view.disk.body = saved + "\nMore\n";
    view.disk.version = "v-reopened";
    await view.reconcile();
    expect(
      view.editor.children.map((node) => [
        (node as TElement).type,
        NodeApi.string(node),
      ]),
    ).toEqual([
      ["h1", "Plan"],
      ["p", "Heading"],
      ["p", "======="],
      ["p", "local"],
      ["p", "======="],
      ["p", "Status: remote edit"],
      ["p", "Footer"],
      ["p", "More"],
    ]);
  } finally {
    await view.cleanup();
  }
});

test("Apply that leaves a marker line in a code block writes the Page and names the refused resolution", async () => {
  const path = "pages/cheat-sheet.md";
  const view = await harness(path, "Plain\n");
  try {
    view.disk.body = [
      "# Шпаргалка",
      "",
      "```text",
      "<<<<<<< HEAD",
      "```",
      "",
      "<<<<<<< HEAD",
      "Спорный абзац A.",
      "=======",
      "Спорный абзац B.",
      ">>>>>>> other",
      "",
      "Конец",
      "",
    ].join("\n");
    view.disk.version = "v-merge";
    await view.reconcile();
    await view.conflict([path]);
    // Svode keeps the marker line of the code block; the backend refuses it.
    view.disk.resolveError = markersRefusal(path);
    applyAmbiguous(view.editor);
    const shown = await toastsResolving(() => view.save());
    expect(view.writes.map((write) => write.content)).toEqual([
      "# Шпаргалка\n\n```text\n<<<<<<< HEAD\n```\n\n\\<\\<\\<\\<\\<\\<\\< HEAD\n\nСпорный абзац A.\n\n\\=======\n\nСпорный абзац B.\n\nКонец\n",
    ]);
    expect(view.resolves).toEqual([[path]]);
    expect(view.disk.conflicted).toEqual([path]);
    expect(view.writeBlocks).toEqual([]);
    expect(shown).toEqual([
      {
        type: "error",
        title: m.git_resolve_page_failed({ page: "Plan" }),
        description: m.git_resolve_page_markers(),
      },
    ]);
  } finally {
    await view.cleanup();
  }
});

/** A draft of `path` whose source then changed outside Svode, reported as a conflict. */
async function openSourceConflict(
  path: string,
  status: "ready" | "read_failed" = "ready",
) {
  const view = await harness(path, "Plan\n\nMiddle\n");
  appendToBlock(view.editor, "Middle", " edited");
  useEditorStore.getState().markUnsaved(SPACE, path);
  view.holdDraft();
  view.disk.body = "Changed outside\n";
  view.disk.version = "v-external";
  view.disk.readFails = status === "read_failed";
  await view.reconcile();
  expect(view.conflicts.at(-1)?.status).toBe(status);
  // The external edit left the file changed in the working tree.
  view.disk.dirty = true;
  await act(() => refreshGitSpaceStatus(SPACE));
  return view;
}

async function untilResolved(view: Awaited<ReturnType<typeof harness>>) {
  await act(async () => {
    for (let turn = 0; turn < 40 && view.conflicts.at(-1) !== null; turn++)
      await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(view.conflicts.at(-1)).toBeNull();
}

for (const status of ["ready", "read_failed"] as const) {
  test(`an explicit commit during a ${status} source conflict writes and commits nothing and returns the refusal`, async () => {
    const path = `pages/refused-${status}.md`;
    const view = await openSourceConflict(path, status);
    try {
      const space = { kind: "space", path: "", label: "space" } as const;
      for (const refusal of [
        await view.commitPage(),
        await view.commitArea(),
        await view.commitArea(space),
      ]) {
        expect(refusal?.path).toBe(path);
        expect(refusal?.title).toBe("Plan");
      }
      expect(view.writes).toEqual([]);
      expect(view.commits).toEqual([]);
      // The surface of the entry presents the refusal, not the writer.
      expect(view.versionChoices).toEqual([]);
      (await view.commitPage())!.chooseVersion();
      expect(view.versionChoices).toEqual([path]);
    } finally {
      await view.cleanup();
    }
  });
}

test("after loading the file version the next explicit commit commits the file version", async () => {
  const path = "pages/refused-then-loaded.md";
  const view = await openSourceConflict(path);
  try {
    expect((await view.commitPage()) === null).toBe(false);
    await act(async () => view.conflicts.at(-1)!.loadFile());
    await untilResolved(view);
    useEditorStore.getState().clearUnsaved(SPACE, path);

    expect(await view.commitPage()).toBeNull();
    expect(view.writes.map((write) => write.content)).toEqual([
      "Changed outside\n",
    ]);
    expect(view.commits).toEqual([
      { command: "git_commit_file", paths: [path] },
    ]);

    view.disk.dirty = true;
    expect(await view.commitArea()).toBeNull();
    expect(view.commits.at(-1)).toEqual({
      command: "git_commit_paths",
      paths: [path],
    });
  } finally {
    await view.cleanup();
  }
});

test("after writing my text the next explicit commit commits the editor text", async () => {
  const path = "pages/refused-then-written.md";
  const view = await openSourceConflict(path);
  try {
    expect((await view.commitArea()) === null).toBe(false);
    await act(async () => view.conflicts.at(-1)!.writeDraft());
    await untilResolved(view);
    expect(view.commits).toEqual([]);

    expect(await view.commitPage()).toBeNull();
    expect(view.writes.at(-1)?.content).toBe(serialized(view.editor));
    expect(view.writes.at(-1)?.content.includes("Middle edited")).toBe(true);
    expect(view.commits).toEqual([
      { command: "git_commit_file", paths: [path] },
    ]);

    view.disk.dirty = true;
    useEditorStore.getState().markUnsaved(SPACE, path);
    expect(await view.commitArea()).toBeNull();
    expect(view.commits.at(-1)).toEqual({
      command: "git_commit_paths",
      paths: [path],
    });
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

const hookRefusal = {
  kind: "git_save_failed",
  repository: "QA Project",
  stage: "commit",
  cause: "hook",
  reason: "command_failed",
  exitCode: 1,
  pathCount: 0,
  pathSample: null,
};

/** Toasts shown while `run` ran, by title and description. */
async function toastsDuring(run: () => Promise<unknown>) {
  const before = toast.getToasts().length;
  await run();
  return toast
    .getToasts()
    .slice(before)
    .map((item) => ({
      type: "type" in item ? item.type : undefined,
      title: "title" in item ? item.title : undefined,
      description: "description" in item ? item.description : undefined,
    }));
}

const hookToast = {
  type: "error" as const,
  title: gitSaveErrorDescription(gitSaveErrorFromError(hookRefusal)),
  description: undefined,
};

test("the ⌘S toast of a hook refusal names the repository, the commit stage and the hook", () => {
  expect(hookToast.title).toBe(
    `QA Project: ${m.git_save_stage_commit()} ${m.git_failure_cause_hook()} ${m.git_save_cause_exit_code({ code: "1" })}`,
  );
});

test("⌘S whose commit a hook refuses after the write keeps the Page saved, names the refusal once and commits again on the next ⌘S", async () => {
  const path = "pages/hook-refused.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    useEditorStore.getState().markUnsaved(SPACE, path);
    view.disk.commitError = hookRefusal;
    let refusal: GitCommitRefusal | null = null;
    const shown = await toastsDuring(async () => {
      refusal = await view.commitPage("notify");
    });
    expect(refusal).toBeNull();
    expect(view.writes.length).toBe(1);
    expect(view.writes[0].content.includes("Middle edited")).toBe(true);
    expect(view.commits).toEqual([
      { command: "git_commit_file", paths: [path] },
    ]);
    // Saving is not blocked, so the Page neither shows "Not saved" nor asks
    // on leaving; one notification, without the general save failure.
    expect(view.writeBlocks).toEqual([]);
    expect(shown).toEqual([hookToast]);

    // The write cleared the draft and the file stays uncommitted in Git
    // status: the next ⌘S commits it again.
    useEditorStore.getState().clearUnsaved(SPACE, path);
    view.disk.commitError = null;
    const retried = await toastsDuring(() => view.commitPage("notify"));
    expect(view.commits).toEqual([
      { command: "git_commit_file", paths: [path] },
      { command: "git_commit_file", paths: [path] },
    ]);
    expect(retried).toEqual([]);
    expect(view.writeBlocks).toEqual([]);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

test("⇧⌘S whose commit a hook refuses after the write keeps the Page saved and shows only the refusal", async () => {
  const path = "pages/hook-refused-area.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    useEditorStore.getState().markUnsaved(SPACE, path);
    view.disk.commitError = hookRefusal;
    const shown = await toastsDuring(() =>
      view.commitArea(undefined, "notify"),
    );
    expect(view.writes.length).toBe(1);
    expect(view.commits).toEqual([
      { command: "git_commit_paths", paths: [path] },
    ]);
    expect(view.writeBlocks).toEqual([]);
    expect(shown).toEqual([hookToast]);

    // Nothing left to write: ⇧⌘S only commits, and names a refusal the same.
    useEditorStore.getState().clearUnsaved(SPACE, path);
    const commitOnly = await toastsDuring(() =>
      view.commitArea(undefined, "notify"),
    );
    expect(view.writes.length).toBe(1);
    expect(view.commits.length).toBe(2);
    expect(commitOnly).toEqual([hookToast]);
    expect(view.writeBlocks).toEqual([]);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

test('a commit "Changes" sends to the Page throws a refusal after the write to it, without blocking the Page or a toast', async () => {
  const path = "pages/hook-refused-changes.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    useEditorStore.getState().markUnsaved(SPACE, path);
    view.disk.commitError = hookRefusal;
    let thrown: unknown = null;
    const shown = await toastsDuring(async () => {
      try {
        await view.commitPage();
      } catch (error) {
        thrown = error;
      }
    });
    expect(thrown).toEqual(hookRefusal);
    expect(view.writes.length).toBe(1);
    expect(view.writeBlocks).toEqual([]);
    expect(shown).toEqual([]);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

test("⌘S whose write fails blocks saving as before and commits nothing", async () => {
  const path = "pages/write-failed.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    appendToBlock(view.editor, "Middle", " edited");
    useEditorStore.getState().markUnsaved(SPACE, path);
    const writeError = { kind: "io", message: "disk full" };
    view.disk.writeError = writeError;
    let thrown: unknown = null;
    const shown = await toastsDuring(async () => {
      try {
        await view.commitPage("notify");
      } catch (error) {
        thrown = error;
      }
    });
    expect(thrown).toEqual(writeError);
    expect(view.writeBlocks).toEqual([writeError]);
    expect(view.commits).toEqual([]);
    // The Page presents the block; the writer adds no notification.
    expect(shown).toEqual([]);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

/** Lets the resolution that follows a write run to its end. */
const settle = () =>
  act(() => new Promise<void>((resolve) => setTimeout(resolve, 20)));

/** Toasts shown while `run` and the resolution after its write ran. */
const toastsResolving = (run: () => Promise<unknown>) =>
  toastsDuring(async () => {
    await run();
    await settle();
  });

test("an autosave of a conflicted Page without marker lines resolves its path, and the last one finishes the merge", async () => {
  const path = "pages/resolved-by-autosave.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    await view.conflict([path, "pages/other.md"]);
    appendToBlock(view.editor, "Middle", " chosen");
    const shown = await toastsResolving(() => view.save());
    expect(view.writes.length).toBe(1);
    expect(view.resolves).toEqual([[path]]);
    expect(view.commits).toEqual([]);
    expect(shown).toEqual([
      {
        type: "info",
        title: m.git_resolve_conflicts_remaining({ page: "Plan", count: "1" }),
        description: undefined,
      },
    ]);

    // The path is resolved: the next autosave writes and resolves nothing.
    appendToBlock(view.editor, "Middle chosen", "!");
    await toastsResolving(() => view.save());
    expect(view.writes.length).toBe(2);
    expect(view.resolves).toEqual([[path]]);

    // The last unresolved path finishes the merge and publishes it quietly.
    await view.conflict([path]);
    appendToBlock(view.editor, "Middle chosen!", "!");
    const last = await toastsResolving(() => view.save());
    expect(view.resolves).toEqual([[path], [path]]);
    expect(last).toEqual([]);
    expect(useGitStore.getState().statuses[SPACE]?.hasConflicts ?? false).toBe(
      false,
    );
  } finally {
    await view.cleanup();
  }
});

test("an autosave of a Page in conflict without an operation resolves its path into an ordinary change", async () => {
  const path = "pages/resolved-without-merge.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    await view.conflict([path], false);
    appendToBlock(view.editor, "Middle", " chosen");
    const shown = await toastsResolving(() => view.save());
    expect(view.resolves).toEqual([[path]]);
    expect(view.commits).toEqual([]);
    expect(shown).toEqual([]);
  } finally {
    await view.cleanup();
  }
});

test("a Page with an unchosen conflict block is neither written nor resolved", async () => {
  const path = "pages/markers-left.md";
  const view = await harness(path, "Plain\n");
  try {
    view.disk.body = [
      "# Plan",
      "",
      "<<<<<<< HEAD",
      "Status: local edit",
      "=======",
      "Status: remote edit",
      ">>>>>>> other",
      "",
    ].join("\n");
    view.disk.version = "v-merge";
    await view.reconcile();
    await view.conflict([path]);
    view.editor.tf.insertText("Typed ", {
      at: view.editor.api.start([0]),
    });
    await toastsResolving(() => view.save());
    expect(view.writes).toEqual([]);
    expect(view.resolves).toEqual([]);
  } finally {
    await view.cleanup();
  }
});

test("an autosave of a Page outside the conflict resolves nothing", async () => {
  const path = "pages/outside-conflict.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    await view.conflict(["pages/other.md"]);
    appendToBlock(view.editor, "Middle", " edited");
    const shown = await toastsResolving(() => view.save());
    expect(view.writes.length).toBe(1);
    expect(view.resolves).toEqual([]);
    expect(shown).toEqual([]);
  } finally {
    await view.cleanup();
  }
});

/** The refusal `git_resolve_continue` sends for a path with marker lines left. */
const markersRefusal = (path: string) => ({
  kind: "git_conflict",
  message: `Git conflict: Conflict markers remain in ${path}`,
  reason: "markers",
  path,
});

test("a refused resolution after an autosave is named at the editor in the interface language and the file stays written", async () => {
  const path = "pages/resolution-refused.md";
  const { getLocale, setLocale } = await import("@/paraglide/runtime.js");
  const locale = getLocale();
  await setLocale("ru", { reload: false });
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    await view.conflict([path]);
    view.disk.resolveError = markersRefusal(path);
    appendToBlock(view.editor, "Middle", " edited");
    const shown = await toastsResolving(() => view.save());
    expect(view.writes.length).toBe(1);
    expect(view.disk.body.includes("Middle edited")).toBe(true);
    expect(view.resolves).toEqual([[path]]);
    // Saving is not blocked: the refusal is not a failed write.
    expect(view.writeBlocks).toEqual([]);
    const reason =
      "В файле остались строки маркеров конфликта. Уберите их, чтобы разрешить конфликт.";
    expect(shown).toEqual([
      {
        type: "error",
        title: "Не удалось разрешить конфликт в «Plan»",
        description: reason,
      },
    ]);
    // The sync error of the Dialog names the same reason.
    expect(Object.values(useGitStore.getState().syncError)).toEqual([reason]);
  } finally {
    await view.cleanup();
    await setLocale(locale, { reload: false });
  }
});

test("⌘S of a conflicted Page goes the same way: it writes, resolves the path, commits nothing and names a refusal without blocking the Page", async () => {
  const path = "pages/resolved-by-save.md";
  const view = await harness(path, "Status: ok\n\nMiddle\n");
  try {
    await view.conflict([path, "pages/other.md"]);
    appendToBlock(view.editor, "Middle", " chosen");
    useEditorStore.getState().markUnsaved(SPACE, path);
    view.disk.resolveError = markersRefusal(path);
    let refusal: GitCommitRefusal | null = null;
    const refused = await toastsResolving(async () => {
      refusal = await view.commitPage("notify");
    });
    expect(refusal).toBeNull();
    expect(view.writes.length).toBe(1);
    expect(view.resolves).toEqual([[path]]);
    expect(view.commits).toEqual([]);
    expect(view.writeBlocks).toEqual([]);
    expect(refused).toEqual([
      {
        type: "error",
        title: m.git_resolve_page_failed({ page: "Plan" }),
        description: m.git_resolve_page_markers(),
      },
    ]);

    view.disk.resolveError = null;
    const shown = await toastsResolving(() => view.commitPage("notify"));
    expect(view.resolves).toEqual([[path], [path]]);
    expect(view.commits).toEqual([]);
    expect(shown).toEqual([
      {
        type: "info",
        title: m.git_resolve_conflicts_remaining({ page: "Plan", count: "1" }),
        description: undefined,
      },
    ]);
  } finally {
    useEditorStore.getState().clearUnsaved(SPACE, path);
    await view.cleanup();
  }
});

/** Toasts shown while `run` and the resolution after its write ran, with the label of their action. */
async function toastsWithActionResolving(run: () => Promise<unknown>) {
  const before = toast.getToasts().length;
  await run();
  await settle();
  return toast
    .getToasts()
    .slice(before)
    .map((item) => ({
      type: "type" in item ? item.type : undefined,
      title: "title" in item ? item.title : undefined,
      action:
        "action" in item &&
        item.action &&
        typeof item.action === "object" &&
        "label" in item.action
          ? item.action.label
          : undefined,
    }));
}

/** Runs the action of the last toast, as a click on it does. */
function openChangesOfLastToast() {
  const last = toast.getToasts().at(-1);
  const action = last && "action" in last ? last.action : undefined;
  if (action && typeof action === "object" && "onClick" in action)
    action.onClick({} as never);
  else throw new Error("the toast has no action");
}

const awaitsChanges = {
  type: "info" as const,
  title: m.git_resolve_page_awaits_changes({ page: "Plan" }),
  action: m.git_resolve_page_open_changes(),
};

for (const kind of ["modify_delete", "rename_delete", "rename_rename"]) {
  test(`autosave, ⌘S and ⇧⌘S of a Page in a ${kind} conflict write it and leave its path unresolved; only the explicit saves name "Changes"`, async () => {
    const path = `pages/${kind}.md`;
    const view = await harness(path, "Status: ok\n\nMiddle\n");
    const opened: ConflictFileTarget[] = [];
    const unregister = registerConflictNavigation({
      openFile: (target) => opened.push(target),
      openPage: () => {},
    });
    try {
      await view.conflict([path, "pages/other.md"], true, { [path]: kind });

      appendToBlock(view.editor, "Middle", " typed");
      const autosaved = await toastsWithActionResolving(() => view.save());
      expect(view.writes.length).toBe(1);
      expect(view.disk.body.includes("Middle typed")).toBe(true);
      expect(view.resolves).toEqual([]);
      expect(autosaved).toEqual([]);

      appendToBlock(view.editor, "Middle typed", "!");
      useEditorStore.getState().markUnsaved(SPACE, path);
      const saved = await toastsWithActionResolving(() =>
        view.commitPage("notify"),
      );
      expect(view.writes.length).toBe(2);
      expect(view.resolves).toEqual([]);
      expect(view.commits).toEqual([]);
      expect(saved).toEqual([awaitsChanges]);
      // Its action opens "Changes" at the Page.
      openChangesOfLastToast();
      expect(opened).toEqual([{ spacePath: SPACE, path }]);

      appendToBlock(view.editor, "Middle typed!", "!");
      useEditorStore.getState().markUnsaved(SPACE, path);
      const savedAll = await toastsWithActionResolving(() =>
        view.commitArea(undefined, "notify"),
      );
      expect(view.writes.length).toBe(3);
      expect(view.resolves).toEqual([]);
      expect(savedAll).toEqual([awaitsChanges]);
    } finally {
      unregister();
      useEditorStore.getState().clearUnsaved(SPACE, path);
      await view.cleanup();
    }
  });
}

for (const kind of ["page_text", "page_properties", "add_add"]) {
  test(`⇧⌘S of a Page in a ${kind} conflict without marker lines still resolves its path`, async () => {
    const path = `pages/${kind}.md`;
    const view = await harness(path, "Status: ok\n\nMiddle\n");
    try {
      await view.conflict([path, "pages/other.md"], true, { [path]: kind });
      appendToBlock(view.editor, "Middle", " chosen");
      useEditorStore.getState().markUnsaved(SPACE, path);
      const shown = await toastsWithActionResolving(() =>
        view.commitArea(undefined, "notify"),
      );
      expect(view.writes.length).toBe(1);
      expect(view.resolves).toEqual([[path]]);
      expect(shown).toContainEqual({
        type: "info",
        title: m.git_resolve_conflicts_remaining({ page: "Plan", count: "1" }),
        action: undefined,
      });
    } finally {
      useEditorStore.getState().clearUnsaved(SPACE, path);
      await view.cleanup();
    }
  });
}

test("while writes are held a due autosave writes nothing and keeps the draft, and a restore writes the edited body the next save goes on from", async () => {
  const h = await harness("pages/held.md", "Before\n");
  try {
    appendToBlock(h.editor, "Before", " edit");
    h.disk.held = true;
    h.holdDraft();
    expect(h.writer().hasPendingSource()).toBe(true);
    await h.save();
    expect(h.writes).toEqual([]);
    expect(h.writer().pendingSourceText()).toBe("Before edit\n");

    let sent: string | null = null;
    await act(() =>
      h.writer().restorePendingSource(async (body) => {
        sent = body;
        h.disk.body = body ?? "";
        h.disk.version = "restored";
        return { writeNonce: "restore", sourceVersion: "restored" };
      }),
    );
    expect(sent as string | null).toBe("Before edit\n");
    h.disk.held = false;
    expect(h.writer().hasPendingSource()).toBe(false);

    appendToBlock(h.editor, "Before edit", " more");
    await h.save();
    expect(h.writes).toEqual([
      { content: "Before edit more\n", sourceVersion: "restored" },
    ]);
  } finally {
    await h.cleanup();
  }
});

test("a held draft is dropped without reading, and a discard of a draft whose file is gone does not fail", async () => {
  const h = await harness("pages/gone.md", "Before\n");
  try {
    appendToBlock(h.editor, "Before", " edit");
    h.holdDraft();
    h.disk.held = true;
    h.disk.missing = true;
    const reads = h.reads();
    await act(() => h.writer().dropPendingSource());
    expect(h.reads()).toBe(reads);
    expect(h.writer().hasPendingSource()).toBe(false);

    h.disk.held = false;
    appendToBlock(h.editor, "Before edit", " again");
    h.holdDraft();
    await act(() => h.writer().discardPendingSource());
    expect(h.reads()).toBe(reads + 1);
    expect(h.writer().hasPendingSource()).toBe(false);
    expect(h.writes).toEqual([]);
  } finally {
    await h.cleanup();
  }
});

test("an external change of a held Page whose file is gone opens no conflict, and its return is reconciled", async () => {
  const h = await harness("pages/back.md", "Before\n");
  try {
    appendToBlock(h.editor, "Before", " edit");
    h.holdDraft();
    h.disk.held = true;
    h.disk.missing = true;
    await h.reconcile();
    expect(h.conflicts.filter(Boolean)).toEqual([]);

    // The file is back changed by another writer: the draft is kept for a choice.
    h.disk.missing = false;
    h.disk.held = false;
    h.disk.body = "Changed\n";
    h.disk.version = "v2";
    await h.reconcile();
    expect(h.conflicts.at(-1)?.status).toBe("ready");
    expect(h.writes).toEqual([]);
  } finally {
    await h.cleanup();
  }
});

test("a draft whose file another writer took away opens no conflict before its Page holds it, and its blocked write stays blocked", async () => {
  const h = await harness("pages/taken.md", "Before\n");
  try {
    appendToBlock(h.editor, "Before", " edit");
    // Its write is refused first, as a locked file refuses it.
    h.disk.writeError = "Permission denied (os error 1)";
    await h.save();
    expect(h.writeBlocks.length).toBe(1);
    h.disk.missing = true;
    h.holdDraft();
    await h.reconcile();
    expect(h.conflicts.filter(Boolean)).toEqual([]);
    expect(h.writer().hasPendingSource()).toBe(true);
    expect(h.writer().pendingSourceText()).toBe("Before edit\n");
  } finally {
    await h.cleanup();
  }
});

test("a restore of a CRLF Page sends its body with the line endings of its source, as a save does", async () => {
  const h = await harness("pages/crlf.md", "First\r\n\r\nSecond\r\n");
  try {
    appendToBlock(h.editor, "Second", " edit");
    h.disk.held = true;
    h.holdDraft();
    let sent: string | null = null;
    await act(() =>
      h.writer().restorePendingSource(async (body) => {
        sent = body;
        return { writeNonce: "restore", sourceVersion: "restored" };
      }),
    );
    expect(sent as string | null).toBe("First\r\n\r\nSecond edit\r\n");
  } finally {
    await h.cleanup();
  }
});
