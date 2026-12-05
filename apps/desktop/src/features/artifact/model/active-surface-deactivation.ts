export type ActiveSurfaceDeactivationResult = "ready" | "blocked";

type ActiveSurfaceDeactivationHandler = () =>
  | ActiveSurfaceDeactivationResult
  | Promise<ActiveSurfaceDeactivationResult>;

interface ContentQuitHold {
  /** The normal active/supplemental guard runs while draft entry is sealed. */
  prepare: () => Promise<ActiveSurfaceDeactivationResult>;
  /** Only the native coordinator's cancellation (or renderer dispose) thaws it. */
  release: () => void;
}

class ActiveSurfaceDeactivationOwner {
  private quitHold: {
    id: symbol;
    revision: number;
    invalidate: () => void;
  } | null = null;
  private draftRevision = 0;
  private draftOwners = new Map<
    symbol,
    {
      hasWork: () => boolean;
      cancelDecision: () => void;
      hasPendingLeave: () => boolean;
    }
  >();
  private holdListeners = new Set<() => void>();

  isQuitHeld = () => this.quitHold !== null;
  quitToken = () => this.quitHold?.id ?? null;
  subscribeQuitHold = (listener: () => void) => {
    this.holdListeners.add(listener);
    return () => this.holdListeners.delete(listener);
  };

  private draftOwnersChanged() {
    this.draftRevision++;
    // A newly mounted/retargeted owner cannot reuse an earlier ready reply.
    this.quitHold?.invalidate();
  }

  registerDraftOwner(
    hasWork: () => boolean,
    cancelDecision: () => void,
    hasPendingLeave: () => boolean,
  ) {
    const key = Symbol();
    this.draftOwners.set(key, { hasWork, cancelDecision, hasPendingLeave });
    this.draftOwnersChanged();
    return () => {
      if (this.draftOwners.delete(key)) this.draftOwnersChanged();
    };
  }

  beginQuitHold(invalidate: () => void): ContentQuitHold | null {
    // A pending navigation flight may mutate the selected content when it
    // completes. Do not join it or grant Quit an approval for another job.
    if (
      this.quitHold ||
      this.inFlight ||
      [...this.draftOwners.values()].some((owner) => owner.hasPendingLeave())
    )
      return null;
    const held = { id: Symbol(), revision: this.draftRevision, invalidate };
    this.quitHold = held;
    for (const listener of this.holdListeners) listener();
    return {
      prepare: async () => {
        if (this.quitHold !== held) return "blocked";
        const result = await this.prepareHandlers(held);
        // Every mounted Page/README body+metadata owner must be settled,
        // even if a surface unexpectedly lost its normal guard registration.
        if (
          this.quitHold !== held ||
          this.draftRevision !== held.revision ||
          result === "blocked" ||
          [...this.draftOwners.values()].some((owner) => owner.hasWork())
        ) {
          return "blocked";
        }
        return "ready";
      },
      release: () => {
        if (this.quitHold !== held) return;
        this.quitHold = null;
        for (const owner of this.draftOwners.values()) owner.cancelDecision();
        for (const listener of this.holdListeners) listener();
      },
    };
  }

  private registration = 0;
  private supplemental = new Set<ActiveSurfaceDeactivationHandler>();

  registerSupplemental(handler: ActiveSurfaceDeactivationHandler) {
    this.supplemental.add(handler);
    return () => {
      this.supplemental.delete(handler);
    };
  }
  private handler: ActiveSurfaceDeactivationHandler | null = null;
  private inFlight: Promise<ActiveSurfaceDeactivationResult> | null = null;
  private awaitingDecision = false;
  private decisionListeners = new Set<() => void>();

  register(handler: ActiveSurfaceDeactivationHandler) {
    const registration = ++this.registration;
    this.handler = handler;
    return () => {
      if (registration !== this.registration) return;
      this.handler = null;
      this.inFlight = null;
      this.awaitingDecision = false;
    };
  }

  /** A handler of the current flight now waits for the user, not for work. */
  markAwaitingDecision() {
    if (!this.inFlight || this.awaitingDecision) return;
    this.awaitingDecision = true;
    for (const listener of this.decisionListeners) listener();
  }

  isAwaitingDecision() {
    return this.awaitingDecision;
  }

  subscribeDecision(listener: () => void) {
    this.decisionListeners.add(listener);
    return () => {
      this.decisionListeners.delete(listener);
    };
  }

  prepare(): Promise<ActiveSurfaceDeactivationResult> | null {
    if (this.quitHold) return Promise.resolve("blocked");
    return this.prepareHandlers();
  }

  private prepareHandlers(
    quit?: NonNullable<ActiveSurfaceDeactivationOwner["quitHold"]>,
  ): Promise<ActiveSurfaceDeactivationResult> | null {
    if (!this.handler && this.supplemental.size === 0) return null;
    if (this.inFlight) return this.inFlight;
    const handlers = [...this.supplemental].reverse();
    if (this.handler) handlers.push(this.handler);
    const promise = Promise.resolve()
      .then(async () => {
        for (const handler of handlers) {
          if (quit && this.quitHold !== quit) return "blocked" as const;
          if ((await handler()) !== "ready") return "blocked" as const;
        }
        return "ready" as const;
      })
      .catch(() => "blocked" as const)
      .finally(() => {
        if (this.inFlight !== promise) return;
        this.inFlight = null;
        this.awaitingDecision = false;
      });
    this.inFlight = promise;
    return promise;
  }
}

const activeSurfaceDeactivationOwner = new ActiveSurfaceDeactivationOwner();

export function registerActiveContentDeactivation(
  handler: ActiveSurfaceDeactivationHandler,
) {
  return activeSurfaceDeactivationOwner.register(handler);
}

export function prepareActiveContentDeactivation() {
  return activeSurfaceDeactivationOwner.prepare();
}

/**
 * Called by a deactivation handler that asks the user before it resolves, so
 * the pending transition stops presenting itself as loading meanwhile.
 */
export function markActiveContentAwaitingDecision() {
  activeSurfaceDeactivationOwner.markAwaitingDecision();
}

export function isActiveContentAwaitingDecision() {
  return activeSurfaceDeactivationOwner.isAwaitingDecision();
}

export function subscribeActiveContentDecision(listener: () => void) {
  return activeSurfaceDeactivationOwner.subscribeDecision(listener);
}

export function registerSupplementalContentDeactivation(
  handler: ActiveSurfaceDeactivationHandler,
) {
  return activeSurfaceDeactivationOwner.registerSupplemental(handler);
}

/** The renderer-wide draft admission gate. Existing writes/flushes continue;
 * only new edit work is refused while the native Quit token is held. */
export function isContentQuitHeld() {
  return activeSurfaceDeactivationOwner.isQuitHeld();
}
export function contentQuitToken() {
  return activeSurfaceDeactivationOwner.quitToken();
}
export function requireContentDraftEditable() {
  if (isContentQuitHeld())
    throw new Error(
      "Content edit refused while Quit is awaiting its draft guard",
    );
}
export function subscribeContentQuitHold(listener: () => void) {
  return activeSurfaceDeactivationOwner.subscribeQuitHold(listener);
}
export function registerQuitDraftOwner(
  hasWork: () => boolean,
  cancelDecision: () => void,
  hasPendingLeave: () => boolean = () => false,
) {
  return activeSurfaceDeactivationOwner.registerDraftOwner(
    hasWork,
    cancelDecision,
    hasPendingLeave,
  );
}
export function beginContentQuitHold(invalidate: () => void) {
  return activeSurfaceDeactivationOwner.beginQuitHold(invalidate);
}
