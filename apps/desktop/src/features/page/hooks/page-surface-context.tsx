import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { toast } from "sonner";

import {
  contentQuitToken,
  markActiveContentAwaitingDecision,
  registerActiveContentDeactivation,
  registerQuitDraftOwner,
} from "@/features/artifact";
import {
  repositoryAccessIsEditable,
  useRepositoryAccess,
  useRepositoryAccessPreflight,
  type RepositoryAccessRequest,
} from "@/features/git";
import * as m from "@/paraglide/messages.js";
import type { PageGoneState } from "../model/source-gone";
import type {
  PageSourceConflict,
  UnconfirmedPageBody,
} from "../model/source-conflict";
import {
  PageDiscardDialog,
  type PageDiscardConfirmation,
  type PageLeaveAction,
} from "../ui/page-discard-dialog";
import {
  usePagePersistence,
  type PageGoneSource,
  type PagePersistenceKind,
  type PagePersistenceParticipant,
} from "./use-page-persistence";

interface PageSurfaceSessionContextValue {
  /** Drops the unsaved work of a gone file and closes the surface (DF-269 R4). */
  closeGoneSource: () => Promise<void>;
  /** Changes each time an explicit commit is refused for this Page's source conflict. */
  commitRefusalRequest: number;
  /** Drops the unsaved drafts and rereads the saved source; false if it failed. */
  discard: () => Promise<boolean>;
  /** The body text with its unsaved edits while the file is gone. */
  goneSourceText: () => string;
  /** Set while the file is gone outside this window and the work is held. */
  goneState: PageGoneState | null;
  /** Keeps the session open with its work after its file disappeared. */
  holdGoneSource: (owner: PageGoneSource) => void;
  /** Whether the session holds unsaved work of any participant. */
  holdsUnsavedWork: () => boolean;
  persistenceError: string | UnconfirmedPageBody | null;
  readOnly: boolean;
  recovery: ReturnType<typeof useRepositoryAccessPreflight>;
  /** Saves pending work before a non-leaving step; false while it is blocked. */
  prepareForNavigation: () => Promise<boolean>;
  /**
   * Saves pending work before leaving the Page, asking the user when blocked;
   * the question names how it is left, a navigation away by default.
   */
  prepareToLeave: (action?: PageLeaveAction) => Promise<boolean>;
  recoverWriteError: (
    error: unknown,
    retry: () => Promise<void>,
  ) => Promise<boolean>;
  /** Holds any failed write of the Page source as a save block; always true. */
  recoverSourceWriteError: (
    error: unknown,
    retry: () => Promise<void>,
  ) => Promise<boolean>;
  registerPersistence: (
    kind: PagePersistenceKind,
    participant: PagePersistenceParticipant,
  ) => () => void;
  /** The save block indicator the user returns to after keeping a blocked draft. */
  registerRecoveryElement: (element: HTMLElement | null) => void;
  /** The title the questions about this Page's unsaved changes name it by. */
  registerTitle: (title: string) => void;
  /** The gone file is back: its held work is saved against it. */
  releaseGoneSource: () => Promise<void>;
  reportSourceConflict: (conflict: PageSourceConflict | null) => void;
  /** Writes the gone file again with the held work. */
  restoreGoneSource: () => Promise<void>;
  retryPersistence: () => Promise<void>;
  runMutation: (operation: () => Promise<void>) => Promise<void>;
  /** Resolves once the saves and mutations queued so far have finished. */
  settled: () => Promise<void>;
  /** Opens the source conflict recovery of this Page after a refused commit. */
  showCommitRefusal: () => void;
  sourceConflict: PageSourceConflict | null;
  /** True while nothing may be written at the Page path. */
  writesHeld: () => boolean;
}

const PageSurfaceSessionContext =
  createContext<PageSurfaceSessionContextValue | null>(null);

interface PageSurfaceSessionProviderProps {
  children: ReactNode;
  displayName: string;
  displayPath: string;
  onOpenRepositorySettings?: (repositoryPath: string) => void;
  registerGlobalDeactivation?: boolean;
  spacePath: string;
  targetKey: string;
}

export function PageSurfaceSessionProvider(
  props: PageSurfaceSessionProviderProps,
) {
  return <PageSurfaceSession key={props.targetKey} {...props} />;
}

function PageSurfaceSession({
  children,
  displayName,
  displayPath,
  onOpenRepositorySettings,
  registerGlobalDeactivation = false,
  spacePath,
  targetKey,
}: PageSurfaceSessionProviderProps) {
  const access = useRepositoryAccess(spacePath);
  const recovery = useRepositoryAccessPreflight();
  const accessReadOnly = !repositoryAccessIsEditable(access);
  const [readOnly, setReadOnly] = useState(accessReadOnly);

  const makeAccessRequest = useCallback(
    (
      continuation: RepositoryAccessRequest["continuation"],
      intentKey: string,
      intentLabel: string,
      continueIntent: () => void | Promise<void>,
    ): RepositoryAccessRequest => ({
      continuation,
      continue: continueIntent,
      intentKey,
      intentLabel,
      placement: "inline",
      targets: [
        {
          displayName,
          displayPath,
          repositoryPath: spacePath,
          openSettings: onOpenRepositorySettings
            ? () => onOpenRepositorySettings(spacePath)
            : undefined,
        },
      ],
    }),
    [displayName, displayPath, onOpenRepositorySettings, spacePath],
  );
  const {
    closeGoneSource,
    discardChanges,
    flushPersistence,
    goneSourceText,
    goneState,
    holdGoneSource,
    holdsUnsavedWork,
    persistenceError,
    recoverSourceWriteError,
    recoverWriteError,
    registerPersistence,
    releaseGoneSource,
    reportSourceConflict,
    restoreGoneSource,
    retryPersistence,
    runMutation,
    settled,
    sourceConflict,
    writesHeld,
  } = usePagePersistence({
    makeAccessRequest,
    recovery,
    targetKey,
  });

  useEffect(() => {
    if (accessReadOnly === readOnly) return;
    if (accessReadOnly) {
      commitActivePageEdit();
      void flushPersistence();
    }
    let cancelled = false;
    queueMicrotask(() => {
      if (!cancelled) setReadOnly(accessReadOnly);
    });
    return () => {
      cancelled = true;
    };
  }, [accessReadOnly, flushPersistence, readOnly]);

  const prepareForNavigation = useCallback(
    async () => flushPersistence(),
    [flushPersistence],
  );

  const [confirmation, setConfirmationState] =
    useState<PageDiscardConfirmation | null>(null);
  const confirmationRef = useRef<PageDiscardConfirmation | null>(null);
  const setConfirmation = useCallback(
    (next: PageDiscardConfirmation | null) => {
      confirmationRef.current = next;
      setConfirmationState(next);
    },
    [],
  );
  const leaveRef = useRef<Promise<boolean> | null>(null);
  const recoveryElementRef = useRef<HTMLElement | null>(null);
  const registerRecoveryElement = useCallback((element: HTMLElement | null) => {
    recoveryElementRef.current = element;
  }, []);
  const [commitRefusalRequest, setCommitRefusalRequest] = useState(0);
  const showCommitRefusal = useCallback(
    () => setCommitRefusalRequest((request) => request + 1),
    [],
  );
  const titleRef = useRef(displayName);
  const registerTitle = useCallback((title: string) => {
    titleRef.current = title;
  }, []);

  const prepareToLeave = useCallback(
    (action: PageLeaveAction = "leave") => {
      if (leaveRef.current) return leaveRef.current;
      const quit = contentQuitToken();
      // The entire leave flight (not just its decision) belongs to the
      // source's current navigation. Quit must not join someone else's
      // pending leave operation or cancel its existing dialog.
      const request = Promise.resolve()
        .then(async () => {
          if (await flushPersistence()) return true;
          if (quit !== null && contentQuitToken() !== quit) return false;
          return new Promise<boolean>((resolve) => {
            markActiveContentAwaitingDecision();
            setConfirmation({ action, resolve, title: titleRef.current });
          });
        })
        .finally(() => {
          if (leaveRef.current === request) leaveRef.current = null;
        });
      leaveRef.current = request;
      return request;
    },
    [flushPersistence, setConfirmation],
  );

  const discard = useCallback(async () => {
    try {
      await discardChanges();
      return true;
    } catch (error) {
      console.error("Failed to discard Page changes:", error);
      toast.error(m.page_discard_error());
      return false;
    }
  }, [discardChanges]);

  const resolveConfirmation = useCallback(
    async (discarded: boolean) => {
      const current = confirmationRef.current;
      if (!current) return;
      setConfirmation(null);
      current.resolve(discarded && (await discard()));
    },
    [discard, setConfirmation],
  );

  const hasPendingLeave = useCallback(() => leaveRef.current !== null, []);
  const cancelQuitDecision = useCallback(() => {
    const current = confirmationRef.current;
    if (!current) return;
    setConfirmation(null);
    current.resolve(false);
  }, [setConfirmation]);
  useLayoutEffect(
    () =>
      registerQuitDraftOwner(
        holdsUnsavedWork,
        cancelQuitDecision,
        hasPendingLeave,
      ),
    [holdsUnsavedWork, cancelQuitDecision, hasPendingLeave],
  );

  useEffect(() => {
    if (!registerGlobalDeactivation) return;
    return registerActiveContentDeactivation(async () =>
      (await prepareToLeave()) ? "ready" : "blocked",
    );
  }, [prepareToLeave, registerGlobalDeactivation]);

  const value = useMemo<PageSurfaceSessionContextValue>(
    () => ({
      closeGoneSource,
      commitRefusalRequest,
      discard,
      goneSourceText,
      goneState,
      holdGoneSource,
      holdsUnsavedWork,
      persistenceError,
      prepareForNavigation,
      prepareToLeave,
      readOnly,
      recoverSourceWriteError,
      recoverWriteError,
      recovery,
      registerPersistence,
      registerRecoveryElement,
      registerTitle,
      releaseGoneSource,
      reportSourceConflict,
      restoreGoneSource,
      retryPersistence,
      runMutation,
      settled,
      showCommitRefusal,
      sourceConflict,
      writesHeld,
    }),
    [
      closeGoneSource,
      commitRefusalRequest,
      discard,
      goneSourceText,
      goneState,
      holdGoneSource,
      holdsUnsavedWork,
      persistenceError,
      prepareForNavigation,
      prepareToLeave,
      readOnly,
      recoverSourceWriteError,
      recoverWriteError,
      recovery,
      registerPersistence,
      registerRecoveryElement,
      registerTitle,
      releaseGoneSource,
      reportSourceConflict,
      restoreGoneSource,
      retryPersistence,
      runMutation,
      settled,
      showCommitRefusal,
      sourceConflict,
      writesHeld,
    ],
  );

  return (
    <PageSurfaceSessionContext.Provider value={value}>
      {children}
      <PageDiscardDialog
        confirmation={confirmation}
        gone={goneState !== null}
        persistenceError={persistenceError}
        recovery={recovery}
        sourceConflict={sourceConflict}
        onResolve={(discard) => void resolveConfirmation(discard)}
        onKeepFocus={() => recoveryElementRef.current?.focus()}
      />
    </PageSurfaceSessionContext.Provider>
  );
}

export function usePageSurfaceSession() {
  const context = useContext(PageSurfaceSessionContext);
  if (!context)
    throw new Error("Page surface requires PageSurfaceSessionProvider");
  return context;
}

export function useOptionalPageSurfaceSession() {
  return useContext(PageSurfaceSessionContext);
}

function commitActivePageEdit() {
  const activeElement = document.activeElement;
  if (!(activeElement instanceof HTMLElement)) return;
  if (
    !activeElement.matches(
      'input:not([readonly]), textarea:not([readonly]), [contenteditable="true"]',
    )
  ) {
    return;
  }
  activeElement.blur();
}
