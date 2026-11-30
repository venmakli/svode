import { create } from "zustand";
import {
  isActiveContentAwaitingDecision,
  prepareActiveContentDeactivation,
  subscribeActiveContentDecision,
} from "./active-surface-deactivation";
import type {
  ActiveContentSelection,
  ArtifactOpenTarget,
  ArtifactSourceShape,
  ContentPathRetarget,
  ContentRevealRequest,
  OpenArtifactOptions,
  OpenScopeOwnerOptions,
  ScopeOwnerTarget,
} from "./types";

interface ArtifactSelectionState {
  selection: ActiveContentSelection | null;
  activeRevealRequest: ContentRevealRequest | null;
  activePathRetarget: ContentPathRetarget | null;
  /** The selection was opened from the sidebar, which keeps the tree as is. */
  openedFromSidebar: boolean;
  transitionPending: boolean;
  /** The main area shows the selection; the Graph or a session hides it. */
  contentShown: boolean;
  setContentShown: (shown: boolean) => void;
  openArtifact: (
    target: Omit<ArtifactOpenTarget, "spaceId"> & { spaceId?: string | null },
    options?: OpenArtifactOptions,
  ) => void;
  openScopeOwner: (
    owner: ScopeOwnerTarget,
    options?: OpenScopeOwnerOptions,
  ) => void;
  retarget: (fromPath: string, path: string, spaceId?: string | null) => void;
  close: () => void;
}

let nextOpenRequestKey = 1;
let nextArtifactSessionKey = 1;
let nextRevealRequestKey = 1;
let nextPathRetargetKey = 1;
let nextTransitionRequestKey = 1;
let latestTransitionRequestKey = 0;

export function normalizeArtifactTargetPath(path: string): string {
  const normalized = path.replaceAll("\\", "/");
  if (
    normalized.length === 0 ||
    normalized.startsWith("/") ||
    normalized.startsWith("//") ||
    /^[a-zA-Z]:\//.test(normalized)
  ) {
    throw new Error(`Artifact target must be repo-relative: ${path}`);
  }
  const segments = normalized.split("/");
  if (
    segments.some((segment) => !segment || segment === "." || segment === "..")
  ) {
    throw new Error(`Artifact target is not normalized: ${path}`);
  }
  return normalized;
}

export function inferArtifactSourceShape(path: string): ArtifactSourceShape {
  return path.split("/").at(-1)?.toLowerCase() === "readme.md"
    ? "directory"
    : "file";
}

export function selectedContentSpaceId(
  selection: ActiveContentSelection | null,
) {
  return selection?.kind === "artifact"
    ? selection.request.intent.target.spaceId
    : (selection?.request.owner.spaceId ?? null);
}

function artifactTargetsEqual(
  left: ArtifactOpenTarget,
  right: ArtifactOpenTarget,
) {
  return (
    left.spaceId === right.spaceId &&
    left.path === right.path &&
    left.sourceShape === right.sourceShape &&
    left.semanticHint?.kind === right.semanticHint?.kind &&
    left.semanticHint?.role === right.semanticHint?.role
  );
}

function ownerTargetsEqual(left: ScopeOwnerTarget, right: ScopeOwnerTarget) {
  return (
    left.kind === right.kind &&
    left.spaceId === right.spaceId &&
    (left.kind === "space" ||
      (right.kind !== "space" && left.path === right.path))
  );
}

function ownerPath(owner: ScopeOwnerTarget): string | null {
  return owner.kind === "space" ? null : owner.path;
}

export function selectedContentPath(
  selection: ActiveContentSelection | null,
): string | null {
  return selection?.kind === "artifact"
    ? selection.request.intent.target.path
    : selection
      ? ownerPath(selection.request.owner)
      : null;
}

type SelectionUpdate = Pick<
  ArtifactSelectionState,
  | "selection"
  | "activeRevealRequest"
  | "activePathRetarget"
  | "openedFromSidebar"
>;

function applySelectionTransition(
  set: (
    update:
      | Partial<ArtifactSelectionState>
      | ((state: ArtifactSelectionState) => Partial<ArtifactSelectionState>),
  ) => void,
  update: SelectionUpdate,
) {
  const requestKey = nextTransitionRequestKey++;
  latestTransitionRequestKey = requestKey;
  const deactivation = prepareActiveContentDeactivation();
  if (!deactivation) {
    set({ ...update, transitionPending: false });
    return;
  }

  // Content that asks the user is not loading while the question is open.
  set({ transitionPending: !isActiveContentAwaitingDecision() });
  void deactivation.then((result) => {
    if (requestKey !== latestTransitionRequestKey) return;
    if (result === "ready") {
      set({ ...update, transitionPending: false });
      return;
    }
    set({ transitionPending: false });
  });
}

export const useArtifactSelectionStore = create<ArtifactSelectionState>(
  (set, get) => ({
    selection: null,
    activeRevealRequest: null,
    activePathRetarget: null,
    openedFromSidebar: false,
    transitionPending: false,
    contentShown: true,

    setContentShown: (contentShown) => set({ contentShown }),

    openArtifact: (input, options) => {
      const state = get();
      const target: ArtifactOpenTarget = {
        ...input,
        path: normalizeArtifactTargetPath(input.path),
        spaceId: input.spaceId ?? selectedContentSpaceId(state.selection),
      };
      if (
        state.selection?.kind === "artifact" &&
        artifactTargetsEqual(state.selection.request.intent.target, target) &&
        !options?.reveal &&
        !options?.scopeOpenIntent
      ) {
        return;
      }
      applySelectionTransition(set, {
        selection: {
          kind: "artifact",
          request: {
            key: nextOpenRequestKey++,
            sessionKey: nextArtifactSessionKey++,
            intent: {
              target,
              ...(options?.scopeOpenIntent
                ? { scopeOpenIntent: options.scopeOpenIntent }
                : {}),
            },
          },
        },
        activeRevealRequest: options?.reveal
          ? {
              key: nextRevealRequestKey++,
              path: target.path,
              spaceId: target.spaceId,
            }
          : null,
        activePathRetarget: null,
        openedFromSidebar: options?.fromSidebar === true,
      });
    },

    openScopeOwner: (input, options) => {
      const state = get();
      const owner: ScopeOwnerTarget =
        input.kind !== "space"
          ? { ...input, path: normalizeArtifactTargetPath(input.path) }
          : input;
      if (
        state.selection?.kind === "scope-owner" &&
        ownerTargetsEqual(state.selection.request.owner, owner) &&
        !options?.reveal &&
        !options?.scopeOpenIntent
      ) {
        return;
      }
      const path = ownerPath(owner);
      applySelectionTransition(set, {
        selection: {
          kind: "scope-owner",
          request: {
            key: nextOpenRequestKey++,
            owner,
            intent: options?.scopeOpenIntent ?? { kind: "default" },
          },
        },
        activeRevealRequest:
          options?.reveal && path
            ? {
                key: nextRevealRequestKey++,
                path,
                spaceId: owner.spaceId,
              }
            : null,
        activePathRetarget: null,
        openedFromSidebar: options?.fromSidebar === true,
      });
    },

    retarget: (fromPath, inputPath, spaceId) =>
      set((state) => {
        const path = normalizeArtifactTargetPath(inputPath);
        const targetSpaceId =
          spaceId ?? selectedContentSpaceId(state.selection);
        if (
          selectedContentPath(state.selection) !== fromPath ||
          selectedContentSpaceId(state.selection) !== targetSpaceId ||
          fromPath === path ||
          !state.selection
        ) {
          return state;
        }
        const selection: ActiveContentSelection =
          state.selection.kind === "artifact"
            ? {
                kind: "artifact",
                request: {
                  ...state.selection.request,
                  key: nextOpenRequestKey++,
                  intent: {
                    target: {
                      ...state.selection.request.intent.target,
                      path,
                      sourceShape: inferArtifactSourceShape(path),
                    },
                  },
                },
              }
            : state.selection.request.owner.kind !== "space"
              ? {
                  kind: "scope-owner",
                  request: {
                    ...state.selection.request,
                    owner: { ...state.selection.request.owner, path },
                  },
                }
              : state.selection;
        return {
          selection,
          activeRevealRequest:
            state.activeRevealRequest?.path === fromPath &&
            state.activeRevealRequest.spaceId === targetSpaceId
              ? { ...state.activeRevealRequest, path }
              : state.activeRevealRequest,
          activePathRetarget: {
            key: nextPathRetargetKey++,
            fromPath,
            path,
            spaceId: targetSpaceId,
          },
        };
      }),

    close: () =>
      applySelectionTransition(set, {
        selection: null,
        activeRevealRequest: null,
        activePathRetarget: null,
        openedFromSidebar: false,
      }),
  }),
);

// The active content of each opened copy can be restored after switching
// away. Reveal requests and file movements belong to the old subscription.
const projectContents = new Map<
  string,
  Pick<ArtifactSelectionState, "selection" | "openedFromSidebar">
>();

export function changeActiveContentProject(
  previous: string | null,
  next: string,
) {
  const { selection, openedFromSidebar } = useArtifactSelectionStore.getState();
  if (previous) projectContents.set(previous, { selection, openedFromSidebar });
  latestTransitionRequestKey = nextTransitionRequestKey++;
  useArtifactSelectionStore.setState({
    selection: null,
    openedFromSidebar: false,
    ...projectContents.get(next),
    activeRevealRequest: null,
    activePathRetarget: null,
    transitionPending: false,
  });
}

subscribeActiveContentDecision(() =>
  useArtifactSelectionStore.setState({ transitionPending: false }),
);
