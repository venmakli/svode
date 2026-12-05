import { expect, test } from "bun:test";
import { createPlateEditor } from "platejs/react";
import { beginContentQuitHold } from "@/features/artifact";
import { loadProgrammaticEditorValue } from "../model/programmatic-editor-load";
import {
  QuitDraftInputPlugin,
  registerQuitGuardedEditor,
} from "./quit-draft-input-plugin";

test("body owner refuses late actual editor operations without disabling its programmatic saved readback", () => {
  const editor = createPlateEditor({
    plugins: [QuitDraftInputPlugin],
    value: [{ type: "p", children: [{ text: "draft" }] }],
  });
  registerQuitGuardedEditor(editor);
  const hold = beginContentQuitHold(() => {})!;
  try {
    expect(() =>
      editor.tf.insertText("late", { at: editor.api.end([0]) }),
    ).toThrow(/Quit/);
    expect(editor.children).toEqual([
      { type: "p", children: [{ text: "draft" }] },
    ]);
    // The exact owner's existing saved-value readback remains available
    // for discard and source reconciliation; it is not new user work.
    loadProgrammaticEditorValue(editor, [
      { type: "p", children: [{ text: "saved" }] },
    ]);
    expect(editor.children).toEqual([
      { type: "p", children: [{ text: "saved" }] },
    ]);
  } finally {
    hold.release();
  }
  editor.tf.insertText(" again", { at: editor.api.end([0]) });
  expect(editor.children).toEqual([
    { type: "p", children: [{ text: "saved again" }] },
  ]);
});
