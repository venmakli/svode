import { captureManagedImportCopy } from "@/platform/attachments/attachments-api";
import type { ResolvedEditorDocumentContext } from "./editor-asset-context";

export interface EditorImportIntent {
  context: ResolvedEditorDocumentContext;
  copySession?: number;
  prepared: boolean;
  contentPath: string;
  tail: Promise<unknown>;
  pending: number;
}
const selected = new WeakMap<File, EditorImportIntent>();
const active = new Map<string, EditorImportIntent>();
function ownerKey(
  context: ResolvedEditorDocumentContext,
  copySession: number | undefined,
  path = context.documentPath,
) {
  return JSON.stringify([
    context.projectPath,
    context.sourceSpaceId,
    path,
    copySession,
  ]);
}

export function createEditorImportIntent(
  context: ResolvedEditorDocumentContext,
): EditorImportIntent {
  return {
    context,
    copySession: captureManagedImportCopy(context.projectPath),
    prepared: false,
    contentPath: context.documentPath,
    tail: Promise.resolve(),
    pending: 0,
  };
}

export function rememberEditorImportFiles(
  files: File[],
  intent: EditorImportIntent,
) {
  for (const file of files) selected.set(file, intent);
}
export function editorImportIntentFor(
  file: File,
  context: ResolvedEditorDocumentContext,
): EditorImportIntent {
  const remembered = selected.get(file);
  if (remembered) return remembered;
  const intent = createEditorImportIntent(context);
  return active.get(ownerKey(context, intent.copySession)) ?? intent;
}

/** A picker batch shares its canonical Page handoff. A second selected
 * file cannot try to convert the old leaf after the first succeeded. */
export function runEditorImport<T extends { contentPath: string }>(
  intent: EditorImportIntent,
  operation: (path: string) => Promise<T>,
): Promise<T> {
  intent.pending++;
  const initialKey = ownerKey(intent.context, intent.copySession);
  active.set(initialKey, intent);
  const result = intent.tail.then(async () => {
    if (!intent.prepared) {
      await intent.context.prepareManagedImport?.();
      intent.prepared = true;
    }
    const result = await operation(intent.contentPath);
    intent.contentPath = result.contentPath;
    active.set(
      ownerKey(intent.context, intent.copySession, result.contentPath),
      intent,
    );
    return result;
  });
  intent.tail = result;
  void result
    .finally(() => {
      if (--intent.pending === 0) {
        for (const [key, entry] of active)
          if (entry === intent) active.delete(key);
      }
    })
    .catch(() => undefined);
  return result;
}
