/** One recipient's admission. Reopening the same key can change the session. */
export function createCopyAddress(
  isRemoteCopyKey: (key: string | null | undefined) => boolean,
) {
  let selection = {};
  let activeProject: string | undefined;
  let activeSession: number | undefined;
  const listeners = new Set<() => void>();

  return {
    isRemoteCopyKey,
    setActiveHostOwnedProject(project: string | undefined) {
      selection = {};
      activeProject = project;
    },
    isHostOwnedProject(project: string | null | undefined) {
      return (
        isRemoteCopyKey(project) ||
        (typeof project === "string" && activeProject === project)
      );
    },
    subscribeActiveCopySession(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    setActiveCopySession(session: number | undefined) {
      if (session === activeSession) return;
      selection = {};
      activeSession = session;
      listeners.forEach((listener) => listener());
    },
    captureSelection() {
      const original = selection;
      return () => selection === original;
    },
    getActiveCopySession() {
      return activeSession;
    },
    isCurrentCopySession(session: number | undefined) {
      return session === undefined || activeSession === session;
    },
  };
}

export type CopyAddress = ReturnType<typeof createCopyAddress>;
