/** A Desktop route key issued for a project or Space on another machine. */
export function isRemoteCopyKey(key: string | null | undefined): boolean {
  return key?.startsWith("svode-remote:") === true;
}

// A same-machine prepared opening retains the physical path used by device
// intents. Only an explicit opening can classify that root's project reads
// as host-owned; this is consumer evidence, NOT authority to issue a source.
const activeHostOwnedProjects = new WeakMap<Window, string>();

export function setActiveHostOwnedProject(project: string | undefined): void {
  const window = globalThis.window;
  if (!window) return;
  if (project === undefined) activeHostOwnedProjects.delete(window);
  else activeHostOwnedProjects.set(window, project);
}

export function isHostOwnedProject(project: string | null | undefined): boolean {
  return isRemoteCopyKey(project) ||
    (typeof project === "string" && activeHostOwnedProjects.get(globalThis.window) === project);
}

// An opening has a shorter lifetime than the copy key. A signal already
// queued by the native side can arrive after switching away and back.
const activeCopySessions = new WeakMap<Window, number>();
const activeCopyListeners = new WeakMap<Window, Set<() => void>>();

/** A project can rebind the same copy key to a new window admission. */
export function subscribeActiveCopySession(listener: () => void): () => void {
  const window = globalThis.window;
  if (!window) return () => {};
  const listeners = activeCopyListeners.get(window) ?? new Set<() => void>();
  activeCopyListeners.set(window, listeners);
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function setActiveCopySession(session: number | undefined): void {
  const window = globalThis.window;
  if (!window || activeCopySessions.get(window) === session) return;
  if (session === undefined) activeCopySessions.delete(window);
  else activeCopySessions.set(window, session);
  activeCopyListeners.get(window)?.forEach((listener) => listener());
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
