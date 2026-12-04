import { useState, useLayoutEffect, useSyncExternalStore } from "react";
import {
  ReadmeWriteSession,
  type ReadmeWriteOptions,
} from "../model/readme-write-session";

export function useReadmeWrites({
  targetKey,
  ...options
}: ReadmeWriteOptions & { targetKey: string }) {
  const [holder, setHolder] = useState(() => ({
    key: targetKey,
    session: new ReadmeWriteSession(targetKey),
  }));
  let session = holder.session;
  if (holder.key !== targetKey) {
    // Only the previous owner can explicitly adopt a canonical handoff.
    // An unrelated Page key retires its metadata session as before.
    if (!session.matchesTarget(targetKey))
      session = new ReadmeWriteSession(targetKey);
    setHolder({ key: targetKey, session });
  }
  useLayoutEffect(() => {
    session.configure(options);
  });
  useLayoutEffect(() => {
    session.activate();
    return () => session.dispose();
  }, [session]);
  const snapshot = useSyncExternalStore(
    session.subscribe,
    session.getSnapshot,
    session.getSnapshot,
  );
  return {
    ...snapshot,
    createReadme: session.createReadme,
    adoptPath: session.adoptPath,
    updateField: session.updateField,
    flush: session.flush,
    retry: session.retry,
    discard: session.discard,
    holdsError: session.holdsError,
    hasWork: session.hasWork,
  };
}
