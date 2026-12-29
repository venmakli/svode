import isEqual from "lodash/isEqual.js";
import { coalesceRefresh } from "@/shared/lib/coalesce-refresh";
import { listenRuntimeSpaceRefresh } from "@/platform/runtime/signals";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useMemo,
  useState,
} from "react";
import { toast } from "sonner";
import {
  agentSessionTargetFor,
  useSavedProjectSessions,
  type AgentSession,
  type SavedProjectSessions,
} from "@/features/agent-sessions";
import {
  homeProjectSnapshot,
  type HomeProjectSnapshot,
  type HomeProjectAvailability,
} from "@/features/home";
import {
  hideNowRow,
  useProjectNavigationStore,
  type NavigationKey,
  type NavigationResolvedItem,
  type NavigationStore,
} from "@/features/navigation";
import {
  getSpaceSnapshot,
  readProjectSpaces,
  useSpaceActions,
  type SpaceInfo,
} from "@/features/space";
import { savedProjectAccessDenied } from "@/platform/runtime/saved-project-error";
import { getNativeErrorMessage } from "@/platform/native/errors";
import { useOpenSessionInMainArea } from "./agent-session-peek-host";
import { passNavigationGuards } from "./navigation-guards";
import { useOpenNavigationArtifact } from "./navigation-sidebar-items";
import { isSessionKey, nowOrderRow, type NowActiveRow } from "./now-model";
import * as m from "@/paraglide/messages.js";

/** How often the objects of an expanded project are read while visible. */
const HOME_PROJECT_READ_INTERVAL_MS = 15_000;

const alreadyGuarded = () => Promise.resolve(true);

export interface InactiveProjectItems {
  /** The project's navigation state, read through its Desktop owner. */
  navigation: NavigationStore;
  prior?: HomeProjectSnapshot;
  spaces: HomeProjectSnapshot["spaces"];
  sessions: SavedProjectSessions;
  /** The Space an artifact or session lives in, as the project names it. */
  spaceName: (spaceId: string | null | undefined) => string | null;
  sessionSpaceName: (session: AgentSession) => string | null;
  /** Reads the navigation state, the sessions and the Spaces again. */
  refresh: () => void;
  /** "Close" of a kept object: it leaves the project's Now. */
  close: (key: NavigationKey) => void;
  /**
   * "Close" of an active session: unkept, it stays out of the project's Now
   * until its next event and keeps working (DF-207 R2).
   */
  closeActive: (row: NowActiveRow) => void;
}

/**
 * The objects of an expanded project that is not the active one, read apart
 * from its runtime: its navigation state, the session lists Desktop holds
 * and its registered Spaces. They are read when it expands, when the window
 * returns to the foreground and periodically while the window is visible.
 */
export function useInactiveProjectItems(
  project: SpaceInfo,
  scope: string,
  denied: () => void,
): InactiveProjectItems {
  const [prior] = useState(() => homeProjectSnapshot(scope));
  const navigation = useProjectNavigationStore(project.path, { scope, denied });
  const sessions = useSavedProjectSessions(
    project.path,
    prior?.sessions,
    denied,
  );
  const spaces = useProjectSpaces(project.path, denied, prior?.spaces);
  const { refresh: refreshSessions, invalidate: invalidateSessions } = sessions;
  const { refresh: refreshSpaces, invalidate: invalidateSpaces } = spaces;

  // Navigation follows its own scoped signal. The two passive sources
  // also need a post-reconnect read, even if a pre-break read is pending.
  useEffect(() => {
    let disposed = false;
    const stop = listenRuntimeSpaceRefresh(project.path, () => {
      if (disposed) return;
      invalidateSessions?.();
      invalidateSpaces();
    }).catch((error: unknown) => {
      if (!disposed) console.warn("Failed to listen for project refresh", error);
    });
    return () => {
      disposed = true;
      void stop.then((release) => release?.());
    };
  }, [project.path, invalidateSessions, invalidateSpaces]);

  const refresh = useCallback(() => {
    void navigation.getState().refresh();
    refreshSessions();
    refreshSpaces();
  }, [navigation, refreshSessions, refreshSpaces]);
  useVisibleRefresh(refresh);

  const spaceName = useCallback(
    (spaceId: string | null | undefined) =>
      spaceId
        ? (spaces.list.find((space) => space.id === spaceId)?.name ?? null)
        : project.name,
    [project.name, spaces.list],
  );
  const sessionSpaceName = useCallback(
    (session: AgentSession) =>
      session.scopeKind === "space"
        ? ((session.linked?.spaces ?? spaces.list).find(
            (space) =>
              space.id === session.spaceId || space.path === session.spacePath,
          )?.name ?? null)
        : (session.linked?.machineName ?? project.name),
    [project.name, spaces.list],
  );
  const close = useCallback(
    (key: NavigationKey) => {
      navigation
        .getState()
        .unkeep([key])
        .catch((error: unknown) => {
          toast.error(m.navigation_close_failed(), {
            description: getNativeErrorMessage(error),
          });
        });
    },
    [navigation],
  );

  const closeActive = useCallback(
    (row: NowActiveRow) => {
      const projectPath = navigation.getState().projectPath;
      if (projectPath) hideNowRow(projectPath, nowOrderRow(row));
      if (row.kept) close(row.kept.key);
    },
    [close, navigation],
  );

  return {
    navigation,
    prior,
    spaces: spaces.list,
    sessions,
    spaceName,
    sessionSpaceName,
    refresh,
    close,
    closeActive,
  };
}

/** The registered Spaces of a project, read from its config. */
function useProjectSpaces(
  projectPath: string,
  denied: () => void,
  initial: HomeProjectSnapshot["spaces"] = [],
) {
  const [list, setList] = useState(initial);
  const reads = useMemo(
    () =>
      coalesceRefresh(async (current) => {
        try {
          const spaces = await readProjectSpaces(projectPath);
          if (!current()) return;
          const next = spaces.map(({ id, path, name }) => ({ id, path, name }));
          setList((previous) => (isEqual(previous, next) ? previous : next));
        } catch (error) {
          if (!current()) return;
          if (savedProjectAccessDenied(error)) denied();
          else console.warn("list_spaces failed:", error);
        }
      }),
    [projectPath, denied],
  );
  useEffect(() => {
    void reads.refresh();
    return reads.cancel;
  }, [reads]);
  return { list, ...reads };
}

/** Runs `refresh` on a return to the foreground and periodically while visible. */
function useVisibleRefresh(refresh: () => void) {
  const latest = useRef(refresh);
  useEffect(() => {
    latest.current = refresh;
  });
  useEffect(() => {
    const refreshVisible = () => {
      if (document.visibilityState === "visible") latest.current();
    };
    const interval = window.setInterval(
      refreshVisible,
      HOME_PROJECT_READ_INTERVAL_MS,
    );
    document.addEventListener("visibilitychange", refreshVisible);
    window.addEventListener("focus", refreshVisible);
    return () => {
      window.clearInterval(interval);
      document.removeEventListener("visibilitychange", refreshVisible);
      window.removeEventListener("focus", refreshVisible);
    };
  }, []);
}

/**
 * Opens an object of a project that is not the active one: after the
 * guards the project becomes active and the object opens in the main area.
 * A project of another window opens it there, after that window's guards.
 * Resolves false when the guards or the activation stopped it.
 */
export function useOpenInactiveProjectItem(
  project: SpaceInfo,
  availability: HomeProjectAvailability,
  onActivateContent: () => void,
) {
  const generation = useRef(0);
  useLayoutEffect(() => {
    const version = generation.current;
    return () => {
      generation.current = version + 1;
    };
  }, [project.id, project.path, availability]);
  const { activateHomeRoot } = useSpaceActions();
  const openArtifact = useOpenNavigationArtifact({
    onActivateContent,
    onBeforeNavigation: alreadyGuarded,
  });
  const openSession = useOpenSessionInMainArea();

  return useCallback(
    async (
      item: NavigationResolvedItem,
      session: AgentSession | null,
    ): Promise<boolean> => {
      const beforeGuard = generation.current;
      const elsewhere = availability === "otherWindow";
      if (!elsewhere && !(await passNavigationGuards())) return false;
      if (beforeGuard !== generation.current) return false;
      const entry = await activateHomeRoot(project.id, {
        kind: "open",
        item: {
          key: item.key,
          title: item.title,
          ...(item.icon ? { icon: item.icon } : {}),
        },
      });
      if (entry !== "opened") return entry === "otherWindow";
      const selected = getSpaceSnapshot();
      if (
        selected.activeRootId !== project.id ||
        selected.activeRootPath !== project.path
      )
        return false;
      if (!isSessionKey(item.key)) {
        await openArtifact(item);
      } else if (session) {
        await openSession(agentSessionTargetFor(session), session, {
          focus: "composer",
          guarded: true,
        });
      }
      return true;
    },
    [
      activateHomeRoot,
      availability,
      openArtifact,
      openSession,
      project.id,
      project.path,
    ],
  );
}
