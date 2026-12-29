import {
  useActiveAgentSessions,
  useAgentSessionsReadProject,
  useListedAgentSessions,
  type AgentSession,
  type SavedProjectSessions,
} from "@/features/agent-sessions";
import {
  nowOrderOf,
  useDescribedNavigationItem,
  useNavigationState,
  useNowOrder,
} from "@/features/navigation";
import { useActiveHomeProject } from "@/features/home";
import { useMainAreaObject, type MainAreaObject } from "./main-area-object";
import {
  composeNow,
  nowOrderRow,
  type NowInput,
  type NowRow,
} from "./now-model";

/**
 * The Now rows of the project whose navigation state is in scope, in the
 * one order its surfaces share in this window (DF-206). Until the state is
 * read the order waits: kept objects come first (R5). Until the project's
 * sessions are read (`sessionsRead`) its active sessions are unknown, so
 * the order and the hidden rows of the project are kept as they are. A
 * session that ends while Now shows it is kept in its place (DF-210 R1).
 */
export function useNowRows(
  input: Omit<NowInput, "shown">,
  sessionsRead: boolean,
  displayPath?: string,
): NowRow[] {
  const projectPath = useNavigationState(
    (state) => displayPath ?? (state.loaded ? state.projectPath : null),
  );
  const shown = projectPath ? nowOrderOf(projectPath) : [];
  const rows = composeNow({ ...input, shown });
  const order = useNowOrder(
    projectPath,
    rows.map(nowOrderRow),
    sessionsRead && !displayPath,
  );
  return order.map((index) => rows[index]);
}

const NO_SESSIONS: readonly AgentSession[] = [];

/** Now of the active project with its main area object. */
export function useActiveProjectNow(
  display?: SavedProjectSessions,
  displayPath?: string,
): {
  rows: NowRow[];
  mainObject: MainAreaObject | null;
} {
  const pinned = useNavigationState((state) => state.pinned);
  const kept = useNavigationState((state) => state.kept);
  const projectPath = useNavigationState((state) => state.projectPath);
  const activeSessions = useActiveAgentSessions();
  const sessions = useListedAgentSessions() ?? NO_SESSIONS;
  const readProject = useAgentSessionsReadProject();
  const mainObject = useMainAreaObject();
  const describedArtifact = useDescribedNavigationItem(
    mainObject?.kind === "artifact" ? mainObject.item : null,
  );
  // An item is described by its screen once that found it.
  const described =
    mainObject?.kind === "item"
      ? mainObject.shown
        ? mainObject.item
        : null
      : describedArtifact;
  const rows = useNowRows(
    {
      pinned,
      kept,
      activeSessions: display?.active ?? activeSessions,
      sessions: display?.sessions ?? (display ? NO_SESSIONS : sessions),
      mainObject,
      described,
    },
    display
      ? display.current
      : readProject !== null && readProject === projectPath,
    displayPath,
  );
  return { rows, mainObject };
}

/**
 * Follows Now of the active project while no surface shows it, e.g. on
 * Home with the project collapsed, so a row that leaves and comes back
 * meanwhile comes last. Mount once in app composition.
 */
export function NowOrderTracker({ scope }: { scope?: string }) {
  const { sessions, path, loaded } = useActiveHomeProject(scope, true);
  useActiveProjectNow(sessions, !loaded && path ? path : undefined);
  return null;
}
