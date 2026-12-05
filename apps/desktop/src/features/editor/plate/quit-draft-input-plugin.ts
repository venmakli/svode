import { createPlatePlugin, type PlateEditor } from "platejs/react";
import { requireContentDraftEditable } from "@/features/artifact";
import { isProgrammaticEditorLoad } from "../model/programmatic-editor-load";

const guardedEditors = new WeakSet<PlateEditor>();

/** Initial normalization may run during an unexpected owner mount; arm the
 * persistent body editor before it can accept any user input. */
export function registerQuitGuardedEditor(editor: PlateEditor) {
  guardedEditors.add(editor);
}

/** Synchronous body edit admission, including a late programmatic editor
 * command after the native Quit guard has sealed the window. Existing
 * body saves and the owner's exact programmatic readback still run. */
export const QuitDraftInputPlugin = createPlatePlugin({
  key: "svodeQuitDraftInput",
}).overrideEditor(({ editor, tf: { apply } }) => ({
  transforms: {
    apply(operation) {
      if (
        guardedEditors.has(editor) &&
        operation.type !== "set_selection" &&
        !isProgrammaticEditorLoad(editor)
      ) {
        requireContentDraftEditable();
      }
      apply(operation);
    },
  },
}));
