/** A Desktop route key issued for a project or Space on another machine. */
export function isRemoteCopyKey(key: string | null | undefined): boolean {
  return key?.startsWith("svode-remote:") === true;
}

// An opening has a shorter lifetime than the copy key. A signal already
// queued by the native side can arrive after switching away and back.
const activeCopySessions = new WeakMap<Window, number>();

export function setActiveCopySession(session: number | undefined): void {
  const window = globalThis.window;
  if (!window) return;
  if (session === undefined) activeCopySessions.delete(window);
  else activeCopySessions.set(window, session);
}

export function getActiveCopySession(): number | undefined {
  return activeCopySessions.get(globalThis.window);
}

export function isCurrentCopySession(session: number | undefined): boolean {
  return session === undefined || getActiveCopySession() === session;
}

/** The raw id of a related handle, only for the addressed project and kind. */
export function remoteRelatedId(
  key: string,
  projectKey: string,
  kind: string,
): string | null {
  if (!isRemoteCopyKey(key) || !isRemoteCopyKey(projectKey)) return null;
  try {
    const parts: unknown = JSON.parse(key.slice("svode-remote:".length));
    const project: unknown = JSON.parse(projectKey.slice("svode-remote:".length));
    if (
      Array.isArray(parts) && parts.length === 4 &&
      Array.isArray(project) && project.length === 2 &&
      parts[0] === project[0] && parts[1] === project[1] &&
      parts[2] === kind && typeof parts[3] === "string"
    ) return parts[3];
  } catch { /* An unissued handle cannot address a source. */ }
  return null;
}
