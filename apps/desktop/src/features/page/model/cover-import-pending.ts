/** A pending cover intent belongs to one logical Page/owner, across opening
 * retirement and the deterministic leaf-to-README managed handoff. This is
 * only the renderer's admission gate; the host owns publication and outcomes. */
const listeners = new Set<() => void>();
let pending: ReadonlySet<string> = new Set();

export function coverImportOwnerKey(owner: {
  projectPath: string;
  spacePath: string;
  spaceId: string | null;
  page: { path: string };
}): string {
  const path = owner.page.path;
  // Mirrors the managed owner shape, not a computed storage destination.
  // The canonical result from the host is always used for all writes.
  const logicalPath = /^README\.md$/i.test(path)
    ? "."
    : path.replace(/\/README\.md$|\.md$/i, "");
  return JSON.stringify([
    owner.projectPath,
    owner.spacePath,
    owner.spaceId,
    logicalPath,
  ]);
}

export function pendingCoverImports(): ReadonlySet<string> {
  return pending;
}

export function subscribePendingCoverImports(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function publish(keys: ReadonlySet<string>) {
  pending = keys;
  for (const listener of listeners) listener();
}

export function reserveCoverImport(key: string): (() => void) | null {
  if (pending.has(key)) return null;
  publish(new Set([...pending, key]));
  let released = false;
  return () => {
    if (released) return;
    released = true;
    const keys = new Set(pending);
    keys.delete(key);
    publish(keys);
  };
}
