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
