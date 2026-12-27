import type {
  LfsStateChangedEventDto,
  SpaceStatusDto,
} from "@/platform/space/space-types";
import type {
  PublicationStatusDto,
  SyncResultDto,
} from "@/platform/git/git-types";
import type { createCalls } from "./client";
import type { CopyAddress } from "./copy-address";
import type { RuntimeClient } from "./transport";
import type { ProjectConnectionStatus } from "./connection";

export type FileSignalName = "file:created" | "file:changed" | "file:deleted";

export interface FileSignal {
  space?: string;
  path: string;
  kind?: "page" | "schema" | "app" | "folder" | "unknown";
  isDir?: boolean;
  parentPath?: string | null;
  affectsTree?: boolean;
  affectsMetadata?: boolean;
  writeNonce?: string;
}

export interface ContentRelocationDto {
  from: string;
  to: string;
  /** A parent Page that changed form; only its own file moved. */
  converted: boolean;
}

export type ContentRelocationSignal =
  | { space: string; phase: "started" }
  | { space: string; phase: "finished"; relocations: ContentRelocationDto[] };

export interface RoutineInvalidationSignal {
  ownerKind: "project" | "space" | "collection";
  ownerPath: string;
  projectPath: string;
  spacePath: string;
}

interface SpaceMembership {
  projectPath: string;
  spaceId: string;
}

export type ProjectSpacesSignal =
  | { name: "spaces:list_changed"; payload: { projectPath: string } }
  | {
      name: "space:added";
      payload: SpaceMembership & { spacePath: string; status: SpaceStatusDto };
    }
  | { name: "space:removed"; payload: SpaceMembership }
  | {
      name: "space:status_changed";
      payload: SpaceMembership & {
        oldStatus: SpaceStatusDto;
        newStatus: SpaceStatusDto;
      };
    };

export interface AttachmentsInvalidationSignal {
  projectPath: string;
  spacePath: string;
  ownerPath: string;
  generation: number;
  changes: Array<{
    path: string;
    kind: "page" | "binary" | "boundary";
  }>;
}

export type SignalScope =
  | { kind: "host" }
  | { kind: "execution_host" }
  | { kind: "project"; project: string }
  | { kind: "space"; project: string; space: string };

export interface ActorCatalogInvalidationSignal {
  projectPath: string;
  repositoryId: string;
  generation?: number;
}

export interface AgentActorCatalogInvalidationSignal {
  projectPath: string;
  ownerPath: string;
}

export interface AgentContextInvalidationSignal {
  projectPath: string;
  spacePath: string;
  paths: string[];
}

type ProjectGitOutcome =
  | {
      name: "git:auto-version";
      payload: { repository: string; error: unknown };
    }
  | {
      name: "git:publication";
      payload: PublicationStatusDto & { spacePath: string };
    }
  | {
      name: "git:sync-state";
      payload: {
        repository: string;
        active: boolean;
        /** No person started the operation: it shows no progress. */
        background?: boolean;
        report: SyncResultDto | null;
        error: unknown;
        syncedAt?: number | null;
      };
    };

export type ProjectGitSignal = ProjectGitOutcome & {
  payload: { projectPath: string };
};

type VariablesChangeSignal =
  | null
  | { ownerPath: string }
  | {
      ownerPath: string;
      names: string[];
      revision: string;
      portableChanged: boolean;
    };

export interface RuntimeRefreshSignal {
  name: "runtime:refresh";
  payload: { projectPath: string; spaces: string[] };
}

interface ProjectConnectionNotice {
  projectPath: string;
  status: ProjectConnectionStatus;
}

type RuntimeSignal =
  | { name: "runtime:connection"; payload: ProjectConnectionNotice }
  | RuntimeRefreshSignal
  | { name: "app-settings:variables-changed"; payload: VariablesChangeSignal }
  | {
      name: "app-process:changed";
      payload: { projectPath: string; ownerDirectory: string };
    }
  | {
      name: "navigation:changed" | "personal-view:changed";
      payload: { projectPath: string };
    }
  | { name: "mcp:status-changed"; payload: null }
  | {
      name: "space:assets_changed";
      payload: { projectPath: string; space: string };
    }
  | { name: "space:lfs_state_changed"; payload: LfsStateChangedEventDto }
  | ProjectGitSignal
  | { name: "git-identity:global-changed"; payload: null }
  | { name: "git:committed"; payload: { spacePath: string; repoPath: string } }
  | { name: "git:repository-access-changed"; payload: { repositoryId: string } }
  | { name: "space:dirty"; payload: { space: string; affectsTree: boolean } }
  | {
      name: "space:synced";
      payload: { projectPath: string; spaceId: string | null };
    }
  | ProjectSpacesSignal
  | { name: "projects:changed"; payload: null }
  | { name: "projects:saved-copy-removed"; payload: { projectId: string } }
  | { name: "projects:machine-unbound"; payload: { projectIds: string[] } }
  | { name: FileSignalName; payload: FileSignal }
  | { name: "content:relocation"; payload: ContentRelocationSignal }
  | {
      name: "attachments:invalidated";
      payload: AttachmentsInvalidationSignal;
    }
  | { name: "routines:invalidated"; payload: RoutineInvalidationSignal }
  | { name: "agents:custom-changed" | "agents:enabled-changed"; payload: null }
  | { name: "actors:invalidated"; payload: ActorCatalogInvalidationSignal }
  | {
      name: "agent-actors:invalidated";
      payload: AgentActorCatalogInvalidationSignal;
    }
  | { name: "agent-context:changed"; payload: AgentContextInvalidationSignal };

type SignalListener = (
  signal: RuntimeSignal & { copySession?: number },
) => void;

export function createSignals(
  client: RuntimeClient,
  copy: CopyAddress,
  invokeRuntime: ReturnType<typeof createCalls>["invokeRuntime"],
) {
  const { getActiveCopySession, isCurrentCopySession, isRemoteCopyKey } = copy;
  class RuntimeSignals {
    private connection: Promise<number> | undefined;
    private listeners = new Set<SignalListener>();
    private revision = 0;
    private preparations = new Map<string, Set<Promise<void>>>();
    private pending = new Map<string, Set<Promise<void>>>();
    private scopedInterests = new Map<
      string,
      { count: number; ready: Promise<void> }
    >();
    private watching = new Set<string>();
    private observing = new Map<string, number>();

    connect(): Promise<number> {
      if (this.connection) return this.connection;
      const onMessage: SignalListener = (signal) => {
        if (!isCurrentCopySession(signal.copySession)) return;
        for (const listener of this.listeners) {
          try {
            listener(signal);
          } catch (error) {
            console.error("Runtime signal handler failed:", error);
          }
        }
      };
      this.connection = client
        .request<
          number,
          Parameters<SignalListener>[0]
        >({ type: "connect_signals" }, { onMessage })
        .catch((error: unknown) => {
          this.connection = undefined;
          throw error;
        });
      return this.connection;
    }

    async listen(listener: SignalListener): Promise<() => void> {
      this.listeners.add(listener);
      try {
        await this.connect();
      } catch (error) {
        this.listeners.delete(listener);
        throw error;
      }
      return () => {
        this.listeners.delete(listener);
      };
    }

    async listenScoped(scope: SignalScope, listener: SignalListener) {
      const copySession =
        scope.kind === "execution_host" ||
        (scope.kind !== "host" && isRemoteCopyKey(scope.project))
          ? getActiveCopySession()
          : undefined;
      const stop = await this.listen((signal) => {
        if (!isCurrentCopySession(copySession)) return;
        // A window may observe the client-local project registry as well as
        // its selected execution host. Host invalidations must not cross those
        // independent sources, even when both are delivered to one WebView.
        if (
          scope.kind === "execution_host" &&
          signal.copySession !== copySession
        )
          return;
        listener(signal);
      });
      const key = JSON.stringify(
        scope.kind === "host" || scope.kind === "execution_host"
          ? [scope.kind, copySession]
          : scope.kind === "project"
            ? [scope.kind, scope.project, copySession]
            : [scope.kind, scope.project, scope.space, copySession],
      );
      const interest = this.scopedInterests.get(key) ?? {
        count: 0,
        ready: this.setSignalInterest(scope, true, copySession),
      };
      interest.count += 1;
      this.scopedInterests.set(key, interest);

      let active = true;
      const dispose = () => {
        if (!active) return;
        active = false;
        stop();
        interest.count -= 1;
        if (interest.count > 0) return;
        this.scopedInterests.delete(key);
        void this.setSignalInterest(scope, false, copySession).catch(
          (error) => {
            console.warn("Failed to release runtime signal interest:", error);
          },
        );
      };
      try {
        await interest.ready;
        return dispose;
      } catch (error) {
        dispose();
        throw error;
      }
    }

    private async setSignalInterest(
      scope: SignalScope,
      enabled: boolean,
      copySession?: number,
    ) {
      const interestRevision = ++this.revision;
      const connectionId = await this.connect();
      if (!isCurrentCopySession(copySession)) return;
      await client.request<void>(
        { type: "set_signal_interest", scope, enabled },
        {
          connectionId,
          interestRevision,
          ...(copySession === undefined ? {} : { copySession }),
        },
      );
    }

    // Only snapshot readiness joins in-flight work. Declarations never
    // wait on another declaration's reply.
    private track(
      group: Map<string, Set<Promise<void>>>,
      key: string,
      operation: Promise<void>,
    ) {
      const pending = group.get(key) ?? new Set<Promise<void>>();
      group.set(key, pending);
      const settled = operation
        .catch(() => {})
        .finally(() => {
          pending.delete(settled);
          if (!pending.size) group.delete(key);
        });
      pending.add(settled);
    }

    watchReady(space: string): Promise<void> | undefined {
      const ready = [
        ...(this.preparations.get(space) ?? []),
        ...(this.pending.get(space) ?? []),
      ];
      if (ready.length)
        return Promise.all(ready).then(() => this.watchReady(space));
    }

    trackPreparation(
      project: string,
      space: string,
      preparation: Promise<void>,
    ): void {
      // The operation is already in flight. Its topology fence covers the
      // whole project. The window watches its root and ready children, even
      // when a navigation does not add a new watch. Passive observers of
      // unrelated sources do not participate.
      const targets = new Set([project, space]);
      if (this.watching.has(project)) {
        for (const watched of this.watching) {
          if (!isRemoteCopyKey(watched)) targets.add(watched);
        }
      }
      for (const target of targets) {
        this.track(this.preparations, target, preparation);
      }
    }

    watchSpace(space: string, watch: boolean): Promise<void> {
      const previous = this.interest(space);
      if (watch) this.watching.add(space);
      else this.watching.delete(space);
      return this.updateInterest(space, previous);
    }

    observeSpace(space: string, observe: boolean): Promise<void> {
      const previous = this.interest(space);
      const count = (this.observing.get(space) ?? 0) + (observe ? 1 : -1);
      if (count > 0) this.observing.set(space, count);
      else this.observing.delete(space);
      return this.updateInterest(space, previous);
    }

    private interest(space: string): boolean | undefined {
      if (this.watching.has(space)) return true;
      if (this.observing.has(space)) return false;
      return undefined;
    }

    private updateInterest(
      space: string,
      before: boolean | undefined,
    ): Promise<void> {
      const interest = this.interest(space);
      if (interest === before)
        return this.watchReady(space) ?? Promise.resolve();
      const copySession = isRemoteCopyKey(space)
        ? getActiveCopySession()
        : undefined;
      const revision = ++this.revision;
      const send = async () => {
        const preparing = this.preparations.get(space);
        if (preparing) await Promise.all(preparing);
        const connectionId = await this.connect();
        if (!isCurrentCopySession(copySession)) return;
        await invokeRuntime<void>(
          interest === undefined ? "unwatch_space" : "watch_space",
          interest === undefined ? { space } : { space, watchFiles: interest },
          connectionId,
          revision,
        );
      };
      const update = send();
      this.track(this.pending, space, update);
      return update;
    }
  }

  const signals = new RuntimeSignals();
  /** Join interest registered by the active Space lifecycle before a snapshot. */
  function spaceWatchReady(space: string): Promise<void> | undefined {
    return signals.watchReady(space);
  }

  function trackSpacePreparation(
    project: string,
    space: string,
    preparation: Promise<void>,
  ) {
    signals.trackPreparation(project, space, preparation);
  }

  function updateSpaceWatch(space: string, watch: boolean): Promise<void> {
    return signals.watchSpace(space, watch);
  }

  async function listenFileSignal(
    name: FileSignalName,
    handler: (payload: FileSignal) => void,
    space?: string,
  ): Promise<() => void> {
    return listenSpaceWatchSignal((signal) => {
      if (signal.name !== name) return;
      if (space && signal.payload.space && signal.payload.space !== space)
        return;
      handler(signal.payload);
    }, space);
  }

  function runtimeSignalConnection(): Promise<number> {
    return signals.connect();
  }

  async function listenSpaceWatchSignal(
    listener: SignalListener,
    space?: string,
  ): Promise<() => void> {
    const unlisten = signals.listen((signal) => listener(signal));
    const observing = space ? signals.observeSpace(space, true) : undefined;
    const interest = observing?.catch((error) =>
      console.warn("Failed to observe Space changes:", error),
    );
    let active = true;
    const release = () => {
      if (!active) return;
      active = false;
      if (space) {
        void signals
          .observeSpace(space, false)
          .catch((error) =>
            console.warn("Failed to release Space file changes:", error),
          );
      }
    };
    try {
      const stop = await unlisten;
      await interest;
      return () => {
        stop();
        release();
      };
    } catch (error) {
      release();
      throw error;
    }
  }

  function listenRelocationSignal(
    handler: (payload: ContentRelocationSignal) => void,
  ): Promise<() => void> {
    return signals.listen((signal) => {
      if (signal.name === "content:relocation") handler(signal.payload);
    });
  }

  function listenScopedSignal(scope: SignalScope, listener: SignalListener) {
    return signals.listenScoped(scope, listener);
  }

  function listenProjectConnection(
    handler: (notice: ProjectConnectionNotice) => void,
  ): Promise<() => void> {
    return signals.listen((signal) => {
      if (signal.name === "runtime:connection") handler(signal.payload);
    });
  }

  function listenRuntimeRefresh(
    handler: (refresh: RuntimeRefreshSignal["payload"]) => void,
  ): Promise<() => void> {
    return signals.listen((signal) => {
      if (signal.name === "runtime:refresh") handler(signal.payload);
    });
  }

  function listenRuntimeSpaceRefresh(
    spacePath: string,
    refresh: () => void,
  ): Promise<() => void> {
    return listenRuntimeRefresh(({ projectPath, spaces }) => {
      if (spacePath === projectPath || spaces.includes(spacePath)) refresh();
    });
  }

  return {
    spaceWatchReady,
    trackSpacePreparation,
    updateSpaceWatch,
    listenFileSignal,
    runtimeSignalConnection,
    listenSpaceWatchSignal,
    listenRelocationSignal,
    listenScopedSignal,
    listenProjectConnection,
    listenRuntimeRefresh,
    listenRuntimeSpaceRefresh,
  };
}
