import {
  memo,
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Button } from "@/components/ui/button";
import { SidebarMenuItem } from "@/components/ui/sidebar";
import { Skeleton } from "@/components/ui/skeleton";
import {
  AgentSessionNavigationItem,
  agentSessionNavigationKey,
  agentSessionTargetFor,
  pinnableAgentSessionItem,
  type AgentSession,
  type AgentSessionTarget,
} from "@/features/agent-sessions";
import {
  homeProjectUnavailableReason,
  useActiveHomeProject,
  rememberHomeProject,
  type HomeProjectAvailability,
} from "@/features/home";
import {
  NavigationStoreProvider,
  navigationKeyId,
  useNavigationState,
  type NavigationItem,
  type NavigationKey,
  type NavigationResolvedItem,
} from "@/features/navigation";
import { getSpaceSnapshot, useSpace, type SpaceInfo } from "@/features/space";
import { cn } from "@/shared/lib/utils";
import * as m from "@/paraglide/messages.js";
import { useOpenSessionInMainArea } from "./agent-session-peek-host";
import {
  homeProjectRows,
  type HomeProjectRow,
} from "./home-project-items-model";
import { useShellStore } from "./model";
import {
  NavigationArtifactItem,
  useOpenNavigationArtifact,
} from "./navigation-sidebar-items";
import { isSessionKey, type NowActiveRow } from "./now-model";
import { useActiveProjectNow, useNowRows } from "./now-rows";
import { TemporaryItem } from "./now-sidebar-section";
import {
  useInactiveProjectItems,
  useOpenInactiveProjectItem,
} from "./use-inactive-project-items";
import { useWorkingSetActions } from "./working-set";

interface HomeProjectItemsProps {
  scope?: string;
  project: SpaceInfo;
  availability: HomeProjectAvailability;
  onActivateContent: () => void;
  onBeforeNavigation: () => Promise<boolean>;
}

/**
 * The pinned and current objects under an expanded project of Home: the
 * live navigation of the active project, a separate read of any other.
 */
export function HomeProjectItems({
  scope,
  project,
  availability,
  onActivateContent,
  onBeforeNavigation,
}: HomeProjectItemsProps) {
  const [deniedScope, setDeniedScope] = useState<string>();
  const denied = useCallback(() => {
    if (scope) rememberHomeProject(scope, null);
    setDeniedScope(scope);
  }, [scope]);
  const active = useSpace((state) => state.activeRootId === project.id);
  if (availability !== "available" && availability !== "otherWindow") {
    return <MutedRow>{homeProjectUnavailableReason(availability)}</MutedRow>;
  }
  if (active) {
    return (
      <ActiveProjectItems
        key={scope ?? project.id}
        scope={scope}
        onActivateContent={onActivateContent}
        onBeforeNavigation={onBeforeNavigation}
      />
    );
  }
  if (!scope)
    return <MutedRow>{homeProjectUnavailableReason("unverified")}</MutedRow>;
  if (deniedScope === scope)
    return <RetryRow onRetry={() => setDeniedScope(undefined)} />;
  return (
    <InactiveProjectItems
      denied={denied}
      key={scope}
      scope={scope}
      project={project}
      availability={availability}
      onActivateContent={onActivateContent}
    />
  );
}

function ActiveProjectItems({
  scope,
  onActivateContent,
  onBeforeNavigation,
}: Pick<
  HomeProjectItemsProps,
  "scope" | "onActivateContent" | "onBeforeNavigation"
>) {
  const active = useActiveHomeProject(scope);
  if (!active.display)
    return active.failed ? (
      <RetryRow onRetry={active.retry} />
    ) : (
      <LoadingRows />
    );
  return (
    <NavigationStoreProvider
      fallback={active.loaded ? undefined : active.display}
    >
      <ActiveProjectRows
        active={active}
        onActivateContent={onActivateContent}
        onBeforeNavigation={onBeforeNavigation}
      />
      {active.failed && <RetryRow onRetry={active.retry} />}
    </NavigationStoreProvider>
  );
}

function ActiveProjectRows({
  active: { sessions, path, loaded },
  onActivateContent,
  onBeforeNavigation,
}: Pick<HomeProjectItemsProps, "onActivateContent" | "onBeforeNavigation"> & {
  active: ReturnType<typeof useActiveHomeProject>;
}) {
  const pinned = useNavigationState((state) => state.pinned);
  const kept = useNavigationState((state) => state.kept);
  const { rows, mainObject } = useActiveProjectNow(
    sessions,
    !loaded && path ? path : undefined,
  );
  const mainTarget = useShellStore((state) =>
    state.mainSurface === "session" ? state.mainSessionTarget : null,
  );
  const rootId = useSpace((state) => state.activeRootId);
  const spaces = useSpace((state) => state.spaces);
  const rootName = useSpace((state) => state.activeRootName);
  const currentRole = useRef(true);
  useLayoutEffect(() => {
    currentRole.current = true;
    return () => {
      currentRole.current = false;
    };
  }, []);
  const guarded = async () => {
    if (!(await onBeforeNavigation()) || !currentRole.current) return false;
    const current = getSpaceSnapshot();
    return current.activeRootId === rootId && current.activeRootPath === path;
  };
  const openArtifact = useOpenNavigationArtifact({
    onActivateContent,
    onBeforeNavigation: guarded,
  });
  const openSession = useOpenSessionInMainArea();
  const { closeItem, closeActiveSession } = useWorkingSetActions();

  return (
    <ProjectRows
      rows={homeProjectRows(pinned, rows)}
      mainKeyId={mainObject ? navigationKeyId(mainObject.item.key) : null}
      mainTarget={mainTarget}
      onOpenArtifact={(item) => void openArtifact(item)}
      onOpenSession={async (session) => {
        if (await guarded())
          await openSession(agentSessionTargetFor(session), session, {
            focus: "composer",
            guarded: true,
          });
      }}
      onClose={(key) =>
        void closeItem(
          key,
          kept.some(
            (item) => navigationKeyId(item.key) === navigationKeyId(key),
          ),
        )
      }
      onCloseActive={(row) => void closeActiveSession(row)}
      project={
        !sessions.current && sessions.sessions
          ? {
              sessions: sessions.sessions,
              spaceName: (session) =>
                session.scopeKind === "space"
                  ? ((session.linked?.spaces ?? spaces).find(
                      (space) =>
                        space.id === session.spaceId ||
                        space.path === session.spacePath,
                    )?.name ?? null)
                  : (session.linked?.machineName ?? rootName),
              retry: sessions.refresh,
            }
          : undefined
      }
    />
  );
}

const InactiveProjectItems = memo(function InactiveProjectItems({
  denied,
  scope,
  project,
  availability,
  onActivateContent,
}: {
  scope: string;
  denied: () => void;
  project: SpaceInfo;
  availability: HomeProjectAvailability;
  onActivateContent: () => void;
}) {
  const items = useInactiveProjectItems(project, scope, denied);
  return (
    <NavigationStoreProvider store={items.navigation} fallback={items.prior}>
      <InactiveProjectRows
        scope={scope}
        project={project}
        availability={availability}
        items={items}
        onActivateContent={onActivateContent}
      />
    </NavigationStoreProvider>
  );
});

function InactiveProjectRows({
  scope,
  project,
  availability,
  items: {
    prior,
    spaces,
    sessions,
    spaceName,
    sessionSpaceName,
    refresh,
    close,
    closeActive,
  },
  onActivateContent,
}: {
  project: SpaceInfo;
  availability: HomeProjectAvailability;
  scope: string;
  items: ReturnType<typeof useInactiveProjectItems>;
  onActivateContent: () => void;
}) {
  const loaded = useNavigationState((state) => state.loaded);
  const failed = useNavigationState((state) => state.failed);
  const pinned = useNavigationState((state) => state.pinned);
  const kept = useNavigationState((state) => state.kept);
  const open = useOpenInactiveProjectItem(
    project,
    availability,
    onActivateContent,
  );
  const listed = sessions.sessions ?? [];
  const now = useNowRows(
    {
      pinned,
      kept,
      activeSessions: sessions.active,
      sessions: listed,
      mainObject: null,
      described: null,
    },
    sessions.current,
    !loaded && prior ? project.path : undefined,
  );
  const read = (loaded || !!prior) && sessions.sessions !== null;
  useLayoutEffect(() => {
    if (read && sessions.sessions)
      rememberHomeProject(scope, {
        pinned,
        kept,
        sessions: sessions.sessions,
        spaces,
      });
  }, [read, scope, pinned, kept, sessions.sessions, spaces]);
  const readFailed = failed || sessions.failed;

  if (!read) {
    return readFailed ? <RetryRow onRetry={refresh} /> : <LoadingRows />;
  }
  return (
    <>
      <ProjectRows
        rows={homeProjectRows(pinned, now)}
        mainKeyId={null}
        mainTarget={null}
        onOpenArtifact={(item) => void open(item, null)}
        onOpenSession={(session) =>
          void open(
            { key: agentSessionNavigationKey(session), title: session.title },
            session,
          )
        }
        onClose={close}
        onCloseActive={closeActive}
        project={{
          sessions: listed,
          spaceName: sessionSpaceName,
          retry: refresh,
        }}
        spaceName={(key) =>
          key.kind === "space" || isSessionKey(key)
            ? null
            : spaceName(key.spaceId)
        }
      />
      {readFailed && <RetryRow onRetry={refresh} />}
    </>
  );
}

/** The rows of a project's list, or the muted row of an empty project. */
function ProjectRows({
  rows,
  mainKeyId,
  mainTarget,
  onOpenArtifact,
  onOpenSession,
  onClose,
  onCloseActive,
  project,
  spaceName,
}: {
  rows: HomeProjectRow[];
  mainKeyId: string | null;
  mainTarget: AgentSessionTarget | null;
  onOpenArtifact: (item: NavigationResolvedItem) => void;
  onOpenSession: (session: AgentSession) => void;
  onClose: (key: NavigationKey) => void;
  /** Hides an active session's row until its next event (DF-207 R2). */
  onCloseActive: (row: NowActiveRow) => void;
  /** The list and Space names of a project that is not the active one. */
  project?: {
    sessions: readonly AgentSession[];
    spaceName: (session: AgentSession) => string | null;
    retry?: () => void;
  };
  spaceName?: (key: NavigationKey) => string | null;
}) {
  if (rows.length === 0) {
    return <MutedRow>{m.home_project_items_empty()}</MutedRow>;
  }

  const sessionRow = (
    key: NavigationKey,
    title: string,
    stepItem: NavigationItem | null,
    extra: {
      onClose?: () => void;
      closeKeepsWorking?: boolean;
      pinned?: boolean;
      keepable?: boolean;
    } = {},
  ) => (
    <AgentSessionNavigationItem
      key={navigationKeyId(key)}
      navigationKey={key}
      fallbackTitle={title}
      mainTarget={mainTarget}
      onOpen={onOpenSession}
      stepItem={stepItem}
      project={project}
      {...extra}
    />
  );
  const artifactRow = (
    item: NavigationResolvedItem,
    extra: { onClose?: () => void; pinned?: boolean } = {},
  ) => {
    const id = navigationKeyId(item.key);
    return (
      <NavigationArtifactItem
        key={id}
        item={item}
        active={mainKeyId === id}
        onOpen={() => onOpenArtifact(item)}
        spaceName={spaceName?.(item.key)}
        {...extra}
      />
    );
  };

  return (
    <>
      {rows.map((row) => {
        switch (row.kind) {
          case "pinned":
            return isSessionKey(row.item.key)
              ? sessionRow(row.item.key, row.item.title, row.item, {
                  pinned: true,
                })
              : artifactRow(row.item, { pinned: true });
          case "active": {
            const item = pinnableAgentSessionItem(row.session);
            const key = agentSessionNavigationKey(row.session);
            return sessionRow(key, row.session.title, item, {
              keepable: true,
              onClose: () => onCloseActive(row),
              closeKeepsWorking: true,
            });
          }
          case "kept": {
            const close = () => onClose(row.item.key);
            return isSessionKey(row.item.key)
              ? sessionRow(row.item.key, row.item.title, row.item, {
                  onClose: close,
                })
              : artifactRow(row.item, { onClose: close });
          }
          case "temporary":
            return (
              <TemporaryItem
                key={`temporary:${navigationKeyId(row.temporary.item.key)}`}
                temporary={row.temporary}
                mainTarget={mainTarget}
                onClose={() => onClose(row.temporary.item.key)}
              />
            );
        }
      })}
    </>
  );
}

function MutedRow({ children }: { children: ReactNode }) {
  return (
    <SidebarMenuItem>
      <div className="flex min-h-7 items-center px-2 py-1 text-xs text-sidebar-foreground/50">
        <span className="min-w-0 truncate">{children}</span>
      </div>
    </SidebarMenuItem>
  );
}

function RetryRow({ onRetry }: { onRetry: () => void }) {
  return (
    <SidebarMenuItem>
      <div className="flex min-h-7 items-center gap-2 px-2 py-1 text-xs text-sidebar-foreground/50">
        <span className="min-w-0 flex-1 truncate">
          {m.home_project_items_failed()}
        </span>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="h-6 px-2 text-xs"
          onClick={onRetry}
        >
          {m.app_retry()}
        </Button>
      </div>
    </SidebarMenuItem>
  );
}

function LoadingRows() {
  return (
    <>
      {[0, 1].map((index) => (
        <SidebarMenuItem key={index} aria-hidden>
          <div className="flex h-7 items-center gap-2 rounded-md px-2">
            <Skeleton className="size-4" />
            <Skeleton className={cn("h-3", index === 0 ? "w-24" : "w-32")} />
          </div>
        </SidebarMenuItem>
      ))}
    </>
  );
}
