import { useCallback, useEffect, useRef, useState } from "react";

import {
  getAttachmentsSnapshot,
  subscribeAttachmentOwnerLifecycle,
  subscribeAttachmentsInvalidated,
  subscribeAttachmentRefresh,
  type AttachmentOwnerLifecycleEventDto,
} from "../api/attachments-api";
import {
  attachmentOwnerGenerationKey,
  attachmentOwnerInput,
  sameRuntimePath,
  type AttachmentOwnerRef,
  type AttachmentItem,
  type AttachmentsSnapshot,
} from "../model/types";

import {
  AttachmentSourceSession,
  type AttachmentSourceView,
} from "../model/source-session";

const INVALIDATION_COALESCE_MS = 80;

export function useAttachmentsSource(
  owner: AttachmentOwnerRef,
  onSnapshot?: (snapshot: AttachmentsSnapshot) => void,
) {
  const ownerKey = attachmentOwnerGenerationKey(owner);
  const ownerInput = attachmentOwnerInput(owner);
  const projectPath = ownerInput.projectPath;
  const ownerPath = ownerInput.ownerPath;
  const spaceId = ownerInput.spaceId;
  const spacePath = owner.spacePath;
  const [view, setView] = useState<AttachmentSourceView>({
    state: { phase: "initial" },
    branches: new Map(),
    expanded: new Set(),
  });
  const sessionRef = useRef<AttachmentSourceSession | null>(null);
  const refresh = useCallback(async () => {
    await sessionRef.current?.refresh();
  }, []);
  const loadBranch = useCallback(async (path: string) => {
    await sessionRef.current?.loadBranch(path);
  }, []);
  const toggle = useCallback((path: string) => {
    sessionRef.current?.toggle(path);
  }, []);
  const observeBranch = useCallback(
    (path: string) => sessionRef.current?.observe(path),
    [],
  );
  const retainPeekTarget = useCallback(
    (item: AttachmentItem) => sessionRef.current?.retainPeekTarget(item),
    [],
  );
  const inventory = useCallback(
    () => sessionRef.current?.inventory() ?? null,
    [],
  );

  useEffect(() => {
    const session = new AttachmentSourceSession(
      { ownerPath, projectPath, spaceId },
      getAttachmentsSnapshot,
      (next, snapshot) => {
        setView(next);
        if (snapshot) onSnapshot?.(snapshot);
      },
    );
    let cancelled = false;
    let refreshTimer: ReturnType<typeof setTimeout> | undefined;
    let invalidations: Promise<void> | undefined;
    const unlisten: Array<() => void> = [];
    const retainSubscription = (dispose: () => void) => {
      if (cancelled) dispose();
      else unlisten.push(dispose);
    };
    const connectInvalidations = (): Promise<void> =>
      (invalidations ??= subscribeAttachmentsInvalidated(
        { projectPath, spacePath },
        (event) => {
          if (
            sameRuntimePath(event.projectPath, projectPath) &&
            sameRuntimePath(event.spacePath, spacePath) &&
            (ownerPath === "." ||
              event.ownerPath === ownerPath ||
              event.ownerPath.startsWith(`${ownerPath}/`) ||
              ownerPath.startsWith(`${event.ownerPath}/`) ||
              event.ownerPath === ".")
          ) {
            scheduleRefresh();
          }
        },
      ).then(retainSubscription, () => {
        invalidations = undefined;
      }));
    const scheduleRefresh = () => {
      if (sessionRef.current !== session) return;
      session.invalidate();
      clearTimeout(refreshTimer);
      refreshTimer = setTimeout(() => {
        refreshTimer = undefined;
        void connectInvalidations().then(() => {
          if (sessionRef.current === session) void session.refresh();
        });
      }, INVALIDATION_COALESCE_MS);
    };
    void subscribeAttachmentRefresh(spacePath, scheduleRefresh).then(
      retainSubscription,
      () => undefined,
    );
    void subscribeAttachmentOwnerLifecycle(projectPath, (event) => {
      if (lifecycleAffectsOwner(event, { projectPath, spaceId, spacePath })) {
        scheduleRefresh();
      }
    }).then(retainSubscription, () => undefined);
    queueMicrotask(() => {
      if (!cancelled) setView(session.current);
    });
    const loadInitial = () => {
      if (cancelled) return;
      sessionRef.current = session;
      void session.refreshRoot();
    };
    void connectInvalidations().then(loadInitial);
    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") scheduleRefresh();
    };
    window.addEventListener("focus", scheduleRefresh);
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      session.dispose();
      if (sessionRef.current === session) sessionRef.current = null;
      unlisten.forEach((dispose) => dispose());
      window.removeEventListener("focus", scheduleRefresh);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      clearTimeout(refreshTimer);
    };
  }, [ownerKey, ownerPath, projectPath, spaceId, spacePath, onSnapshot]);

  return {
    refresh,
    loadBranch,
    toggle,
    inventory,
    observeBranch,
    retainPeekTarget,
    ...view,
  };
}

function lifecycleAffectsOwner(
  event: AttachmentOwnerLifecycleEventDto,
  owner: {
    projectPath: string;
    spaceId: string | null;
    spacePath: string;
  },
) {
  if (!sameRuntimePath(event.projectPath, owner.projectPath)) return false;
  const ownerIsRoot = owner.spaceId === null;
  if (event.kind === "synced") {
    return ownerIsRoot
      ? event.spaceId == null
      : event.spaceId === owner.spaceId;
  }
  return ownerIsRoot || event.spaceId === owner.spaceId;
}
