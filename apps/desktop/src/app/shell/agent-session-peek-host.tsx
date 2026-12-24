import { useCallback } from "react";
import {
  AgentSessionPeek,
  requestComposerFocus,
  useOpenNewSession,
  type AgentSession,
  type AgentSessionScopeGroup,
  type AgentSessionTarget,
  type NewSessionStarted,
} from "@/features/agent-sessions";
import { useSpace } from "@/features/space";
import { useShellStore, type MainSessionOpenOptions } from "./model";
import { passNavigationGuards } from "./navigation-guards";
import { useOpenSessionRoutine } from "./open-session-routine";

/**
 * Makes a session the main area object after the guards of the open peek
 * stack and the main area pass, unless the caller passed them (`guarded`).
 * Returns whether it opened. Focus moves into the main area; a row of the
 * sidebar asks for it in the chat's composer instead (`01`, Focus), and a
 * session shown otherwise leaves it in the sidebar.
 */
export function useOpenSessionInMainArea() {
  const showSession = useShowSessionInMainArea();

  return useCallback(
    async (
      sessionTarget: AgentSessionTarget,
      session: AgentSession | null,
      options?: { focus?: "main" | "composer"; guarded?: boolean },
    ) => {
      const { guarded = false, focus = "main" } = options ?? {};
      if (!guarded && !(await passNavigationGuards())) return false;
      showSession(
        sessionTarget,
        sessionSpaceOf(session),
        focus === "composer"
          ? { focus: false, composerFocus: requestComposerFocus() }
          : undefined,
      );
      return true;
    },
    [showSession],
  );
}

/**
 * "New session" in a Space as the main area object: a chat draft with focus
 * in its composer, or without a chat agent a managed terminal with focus in
 * it. The guards pass first: a cancelled one opens nothing. A draft of that
 * Space already in the main area stays the one draft.
 */
export function useStartSessionInMainArea() {
  const showSession = useShowSessionInMainArea();
  const showDraft = useShowDraftInMainArea();
  const openNewSession = useOpenNewSession();

  return useCallback(
    async (scope: AgentSessionScopeGroup) => {
      const { mainSurface, mainSessionDraft } = useShellStore.getState();
      if (
        mainSurface === "session" &&
        mainSessionDraft?.spacePath === scope.path
      ) {
        return;
      }
      if (!(await passNavigationGuards())) return;
      const opening = await openNewSession(scope.path);
      if (!opening) return;
      const space =
        scope.kind === "space" ? { spaceId: scope.scopeId } : { spaceId: null };
      if (opening.kind === "draft") {
        showDraft(opening.draft, space);
      } else {
        showSession(opening.target, space, { focusTerminal: true });
      }
    },
    [openNewSession, showDraft, showSession],
  );
}

/**
 * A request for an agent in a new chat session of a Space as the main area
 * object (Stage 11 1.10, 1.12): `put` writes it into the Space's new session
 * draft, whose composer then takes focus. A draft of that Space already in
 * the main area takes it in place; otherwise the guards pass first, and a
 * cancelled one puts nothing. Resolves whether the request was put.
 */
export function useStartRequestInMainArea() {
  const showDraft = useShowDraftInMainArea();
  const scopes = useSessionScopesBySpacePath();
  return useCallback(
    async (spacePath: string, put: () => void) => {
      const { mainSurface, mainSessionDraft } = useShellStore.getState();
      if (
        mainSurface === "session" &&
        mainSessionDraft?.spacePath === spacePath
      ) {
        put();
        return true;
      }
      if (!(await passNavigationGuards())) return false;
      put();
      showDraft({ draftId: crypto.randomUUID(), spacePath }, scopes(spacePath));
      return true;
    },
    [scopes, showDraft],
  );
}

/** The first send of a main area draft: the created session replaces it. */
export function useShowStartedSessionInMainArea() {
  const showSession = useShowSessionInMainArea();
  const scopes = useSessionScopesBySpacePath();
  return useCallback(
    (started: NewSessionStarted, spacePath: string) =>
      showSession(
        { sessionId: started.sessionId, launchId: null },
        started.session.lease?null:scopes(spacePath),
      ),
    [scopes, showSession],
  );
}

/** The Space reference of a Space path: a registered Space or the root. */
function useSessionScopesBySpacePath() {
  const spaces = useSpace((state) => state.spaces);
  return useCallback(
    (spacePath: string): SessionSpace => {
      const space = spaces.find((candidate) => candidate.path === spacePath);
      return { spaceId: space?.id ?? null };
    },
    [spaces],
  );
}

/** A registered Space by id, null for the project root; unknown if absent. */
type SessionSpace = { spaceId: string | null } | null;

function sessionSpaceOf(session: AgentSession | null): SessionSpace {
  if(session?.linked)return null;
  if (session?.scopeKind === "space" && session.spaceId) {
    return { spaceId: session.spaceId };
  }
  return session?.scopeKind === "project" ? { spaceId: null } : null;
}

function useShowDraftInMainArea() {
  const openSessionDraftMainSurface = useShellStore(
    (state) => state.openSessionDraftMainSurface,
  );
  const openSpace = useSpace((state) => state.openSpace);
  const clearActiveSpace = useSpace((state) => state.clearActiveSpace);
  return useCallback(
    (
      draft: Parameters<typeof openSessionDraftMainSurface>[0],
      space: SessionSpace,
    ) => {
      if (space?.spaceId) {
        void openSpace(space.spaceId);
      } else if (space) {
        clearActiveSpace();
      }
      openSessionDraftMainSurface(draft);
    },
    [clearActiveSpace, openSessionDraftMainSurface, openSpace],
  );
}

function useShowSessionInMainArea() {
  const openSessionMainSurface = useShellStore(
    (state) => state.openSessionMainSurface,
  );
  const openSpace = useSpace((state) => state.openSpace);
  const clearActiveSpace = useSpace((state) => state.clearActiveSpace);

  return useCallback(
    (
      sessionTarget: AgentSessionTarget,
      space: SessionSpace,
      options?: MainSessionOpenOptions,
    ) => {
      // Git sync and changes of the window header follow the session's Space.
      if (space?.spaceId) {
        void openSpace(space.spaceId);
      } else if (space) {
        clearActiveSpace();
      }
      openSessionMainSurface(sessionTarget, options);
    },
    [clearActiveSpace, openSessionMainSurface, openSpace],
  );
}

/** The session peek of the shell; "Expand" opens it in the main area. */
export function AgentSessionPeekHost() {
  const target = useShellStore((state) => state.sessionPeekTarget);
  const composerFocus = useShellStore(state => state.sessionPeekComposerFocus);
  const opening = useShellStore((state) => state.sessionPeekOpening);
  const draft = useShellStore((state) => state.sessionPeekDraft);
  const openSessionPeek = useShellStore((state) => state.openSessionPeek);
  const openAppSettings = useShellStore((state) => state.openAppSettings);
  const focusTerminal = useShellStore(
    (state) => state.sessionPeekFocusTerminal,
  );
  const closeSessionPeek = useShellStore((state) => state.closeSessionPeek);
  const expand = useOpenSessionInMainArea();
  const openSessionRoutine = useOpenSessionRoutine();

  return (
    <AgentSessionPeek
      target={target}
      openingKey={opening}
      composerFocus={composerFocus}
      onForked={(sessionId) => {
        const current = useShellStore.getState();
        if (!target || current.sessionPeekTarget !== target ||
            current.sessionPeekOpening !== opening || current.settingsDestination) return;
        openSessionPeek({ sessionId, launchId: null }, { composerFocus: requestComposerFocus() });
      }}
      draft={draft}
      onDraftStarted={(started) =>
        openSessionPeek({ sessionId: started.sessionId, launchId: null })
      }
      onOpenAgentSettings={() => openAppSettings("providers")}
      focusTerminal={focusTerminal}
      onOpenChange={(open) => {
        if (!open) closeSessionPeek();
      }}
      onExpand={expand}
      onOpenRoutine={openSessionRoutine}
    />
  );
}

/**
 * "New session" in a Space in the session peek over the current context: a
 * chat draft, or without a chat agent a managed terminal.
 */
export function useStartSessionInPeek() {
  const openNewSession = useOpenNewSession();
  const openSessionPeek = useShellStore((state) => state.openSessionPeek);
  const openSessionDraftPeek = useShellStore(
    (state) => state.openSessionDraftPeek,
  );
  return useCallback(
    (spacePath: string) => {
      void openNewSession(spacePath).then((opening) => {
        if (opening?.kind === "draft") openSessionDraftPeek(opening.draft);
        else if (opening) {
          openSessionPeek(opening.target, { focusTerminal: true });
        }
      });
    },
    [openNewSession, openSessionDraftPeek, openSessionPeek],
  );
}
