import type { Descendant } from "platejs";
import type { PlateEditor } from "platejs/react";

const loading = new WeakSet<PlateEditor>();

export function isProgrammaticEditorLoad(editor: PlateEditor) {
  return loading.has(editor);
}

export function loadProgrammaticEditorValue(
  editor: PlateEditor,
  value: Descendant[],
): Descendant[] {
  loading.add(editor);
  try {
    editor.tf.init({ value });
  } finally {
    loading.delete(editor);
  }
  editor.operations.length = 0;
  editor.marks = null;
  editor.selection = null;

  if (editor.history) {
    editor.history.undos.length = 0;
    editor.history.redos.length = 0;
  }

  return editor.children as Descendant[];
}
