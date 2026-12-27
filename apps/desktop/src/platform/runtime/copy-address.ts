import { createCopyAddress, type CopyAddress } from "./projection/copy-address";

const copies = new WeakMap<Window, CopyAddress>();
const unbound = createCopyAddress(isRemoteCopyKey);

// Copy keys also serve the native asset adapter. Reading one must not load IPC.
export function desktopCopy(): CopyAddress {
  const window = globalThis.window;
  if (!window) return unbound;
  let copy = copies.get(window);
  if (!copy) {
    copy = createCopyAddress(isRemoteCopyKey);
    copies.set(window, copy);
  }
  return copy;
}

export function setActiveHostOwnedProject(project: string | undefined): void {
  if (globalThis.window) desktopCopy().setActiveHostOwnedProject(project);
}

export function isHostOwnedProject(
  project: string | null | undefined,
): boolean {
  return desktopCopy().isHostOwnedProject(project);
}

export function subscribeActiveCopySession(listener: () => void): () => void {
  return globalThis.window
    ? desktopCopy().subscribeActiveCopySession(listener)
    : () => {};
}

export function setActiveCopySession(session: number | undefined): void {
  if (globalThis.window) desktopCopy().setActiveCopySession(session);
}

export function getActiveCopySession(): number | undefined {
  return desktopCopy().getActiveCopySession();
}

export function isCurrentCopySession(session: number | undefined): boolean {
  return desktopCopy().isCurrentCopySession(session);
}

/** A Desktop route key issued for a project or Space on another machine. */
export function isRemoteCopyKey(key: string | null | undefined): boolean {
  return key?.startsWith("svode-remote:") === true;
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
    const project: unknown = JSON.parse(
      projectKey.slice("svode-remote:".length),
    );
    if (
      Array.isArray(parts) &&
      parts.length === 4 &&
      Array.isArray(project) &&
      project.length === 2 &&
      parts[0] === project[0] &&
      parts[1] === project[1] &&
      parts[2] === kind &&
      typeof parts[3] === "string"
    )
      return parts[3];
  } catch {
    /* An unissued handle cannot address a source. */
  }
  return null;
}
