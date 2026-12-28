import { FileText } from "lucide-react";
import { useCallback } from "react";
import { ArtifactSurface } from "@/features/artifact/app-shell";
import { fileChangesTarget } from "@/features/changes";
import { PublishMainHeader } from "./main-header-contribution";
import { PageScopeSurface } from "./page-scope-surface";
import {
  useActiveContentSelection,
  useCloseActiveContent,
} from "@/features/artifact";
import type { SpaceInfo, TreeNode } from "@/features/space";
import { SpaceConfigAlert, useSpace } from "@/features/space";
import { EmptyProjectState } from "@/features/space/app-shell";
import {
  createRegisteredSpaceOwner,
  hasScopeCapability,
  knownScopeOwnerFacts,
  ScopeOwnerFactsError,
  type ScopeOwnerKey,
} from "@/features/scope-surfaces";
import {
  Empty,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from "@/components/ui/empty";
import { Skeleton } from "@/components/ui/skeleton";
import { useCollectionRouteState } from "./hooks/use-collection-route-state";
import { useHtmlAppOpening } from "./hooks/use-html-app-opening";
import { useReplacedOwnerKey } from "./hooks/use-replaced-owner-key";
import { useSpaceScopeOwner } from "./hooks/use-space-scope-owner";
import { useShellStore } from "./model";
import { ScopeSurfacePage } from "./scope-surface-page";
import * as m from "@/paraglide/messages.js";

function findNodeInTree(
  nodes: TreeNode[],
  targetPath: string,
): TreeNode | null {
  for (const node of nodes) {
    const folderPath = node.path.replace(/\/readme\.md$/i, "");
    if (node.path === targetPath || folderPath === targetPath) return node;
    const found = findNodeInTree(node.children, targetPath);
    if (found) return found;
  }
  return null;
}

export function ActiveSpaceContent() {
  const { activeRootId, activeRootDegradedRoute, rootSpaces } = useSpace();
  const fallback = activeRootDegradedRoute
    ? rootSpaces.find((project) => project.id === activeRootId)
    : undefined;
  if (fallback?.configUnreadable) {
    // The server admitted this exact window snapshot, but no operational
    // project route. Do not mount the README, artifacts or scope queries.
    return (
      <div className="h-full overflow-y-auto px-6 pt-4">
        <SpaceConfigAlert space={fallback} owner="project" />
      </div>
    );
  }
  return <ActiveOperationalSpaceContent />;
}

function ActiveOperationalSpaceContent() {
  const { selection, activePathRetarget, transitionPending } =
    useActiveContentSelection();
  const collectionRouteState = useCollectionRouteState();
  const closeActiveContent = useCloseActiveContent();
  const { fileTrees, rootSpaces, spaces, activeRootId, activeRootPath } =
    useSpace();
  const openSpaceSettings = useShellStore((state) => state.openSpaceSettings);
  const openRepositorySettings = useCallback(
    (repositoryPath: string) => openSpaceSettings(repositoryPath, "git"),
    [openSpaceSettings],
  );
  const artifactRequest =
    selection?.kind === "artifact" ? selection.request : null;
  const scopeOwnerRequest =
    selection?.kind === "scope-owner" ? selection.request : null;
  const selectionSpaceId =
    artifactRequest?.intent.target.spaceId ??
    scopeOwnerRequest?.owner.spaceId ??
    activeRootId;
  const selectedPath =
    artifactRequest?.intent.target.path ??
    (scopeOwnerRequest?.owner.kind === "collection" ||
    scopeOwnerRequest?.owner.kind === "app-directory"
      ? scopeOwnerRequest.owner.path
      : null);
  const tree = selectionSpaceId ? (fileTrees[selectionSpaceId] ?? []) : [];
  const activeNode = selectedPath ? findNodeInTree(tree, selectedPath) : null;
  const previousActiveNode =
    !activeNode &&
    activePathRetarget?.path === selectedPath &&
    activePathRetarget.spaceId === selectionSpaceId
      ? findNodeInTree(tree, activePathRetarget.fromPath)
      : null;
  const activeNodeSnapshot = activeNode ?? previousActiveNode;
  const activeSpace = selectionSpaceId
    ? [...rootSpaces, ...spaces].find((space) => space.id === selectionSpaceId)
    : null;
  const ownerTargetPath =
    scopeOwnerRequest?.owner.kind === "collection" ||
    scopeOwnerRequest?.owner.kind === "app-directory"
      ? scopeOwnerRequest.owner.path
      : artifactRequest?.intent.target.semanticHint?.kind === "page"
        ? artifactRequest.intent.target.path
        : null;
  const ownerTarget =
    ownerTargetPath && selectionSpaceId && activeSpace?.status === "ready"
      ? {
          spaceId: selectionSpaceId,
          spacePath: activeSpace.path,
          projectPath: activeRootPath ?? activeSpace.path,
          path: ownerTargetPath,
        }
      : null;
  // An App or Collection opened as its README keeps the session of that
  // opening when it moves, as one opened as an owner does.
  const artifactSessionKey = artifactRequest
    ? `artifact:${artifactRequest.sessionKey}`
    : undefined;
  const collectionSessionKey =
    scopeOwnerRequest?.key ?? artifactSessionKey ?? "collection";
  const isArtifactPathRetarget = Boolean(
    activePathRetarget &&
    activePathRetarget.path === selectedPath &&
    activePathRetarget.spaceId === selectionSpaceId,
  );
  // A Collection or App that moved with its folder keeps its session and
  // surface under the key of its new path.
  const retargetedOwnerPath =
    isArtifactPathRetarget && activePathRetarget && selectionSpaceId
      ? collectionOwnerPath(activePathRetarget.fromPath)
      : null;
  const previousCollectionOwnerKey = retargetedOwnerPath
    ? (`collection:${selectionSpaceId}:${retargetedOwnerPath}` as ScopeOwnerKey)
    : undefined;
  const appSessionKey = scopeOwnerRequest?.key ?? artifactSessionKey ?? "app";
  const {
    owner,
    error: ownerError,
    gone: ownerGone,
    retry: retryOwner,
  } = useSpaceScopeOwner({
    target: ownerTarget,
    known:
      ownerTargetPath && activeNodeSnapshot
        ? knownScopeOwnerFacts(ownerTargetPath, activeNodeSnapshot)
        : null,
    retainPrevious: isArtifactPathRetarget,
  });
  // An App with a README is a Page folder that is an App: opened as an App,
  // it shows as one, on the surface its request asks for.
  const appOwner =
    owner?.identityKind === "app-directory" ||
    (owner?.identityKind === "page-directory" &&
      scopeOwnerRequest?.owner.kind === "app-directory" &&
      hasScopeCapability(owner, "app"))
      ? owner
      : null;
  const previousAppOwnerKey = retargetedOwnerPath
    ? (`${appOwner?.identityKind === "page-directory" ? "page" : "app"}:${selectionSpaceId}:${retargetedOwnerPath}` as ScopeOwnerKey)
    : undefined;
  // A README added to or removed from the open App changes its owner key:
  // the new key takes over the surface instead of a new opening.
  const replacedAppOwnerKey = useReplacedOwnerKey(
    scopeOwnerRequest?.key,
    appOwner?.ownerKey,
  );
  // An HTML file of an App opens its App, asked before the Document shows.
  const htmlAppPending = useHtmlAppOpening({
    requestKey: artifactRequest?.key ?? null,
    target: artifactRequest?.intent.target ?? null,
    projectPath: activeRootPath,
    spacePath: activeSpace?.status === "ready" ? activeSpace.path : null,
    rootSpaceId: activeRootId,
  });
  // A Collection or App whose folder is gone closes as a vanished Page does,
  // unless its README keeps unsaved work open (DF-269 R3); a Page closes
  // itself, and a Collection that lost only its README stays.
  const folderOwnerGone =
    ownerGone &&
    (owner?.identityKind === "collection-directory" ||
      owner?.identityKind === "app-directory");

  const activeContent =
    owner?.identityKind === "collection-directory" && selectionSpaceId ? (
      <ScopeSurfacePage
        key={`collection-session:${selectionSpaceId}:${collectionSessionKey}`}
        owner={owner}
        presentation="full"
        routeState={collectionRouteState}
        openIntent={scopeOwnerRequest?.intent}
        openRequestKey={scopeOwnerRequest?.key}
        previousOwnerKey={previousCollectionOwnerKey}
        sessionKey={collectionSessionKey}
        onPageGone={closeActiveContent}
        ownerGone={folderOwnerGone}
      />
    ) : appOwner && selectionSpaceId ? (
      <ScopeSurfacePage
        key={`app-session:${selectionSpaceId}:${appSessionKey}`}
        owner={appOwner}
        presentation="full"
        openIntent={scopeOwnerRequest?.intent}
        openRequestKey={scopeOwnerRequest?.key}
        previousOwnerKey={previousAppOwnerKey ?? replacedAppOwnerKey}
        sessionKey={appSessionKey}
        onPageGone={closeActiveContent}
        ownerGone={folderOwnerGone}
      />
    ) : owner && scopeOwnerRequest && selectionSpaceId ? (
      // A Collection or App target whose marker is gone keeps its owner session.
      <ScopeSurfacePage
        key={`owner-session:${selectionSpaceId}:${scopeOwnerRequest.key}`}
        owner={owner}
        presentation="full"
        sessionKey={scopeOwnerRequest.key}
        onPageGone={closeActiveContent}
      />
    ) : ownerTarget && !owner ? (
      ownerError ? (
        <div className="px-8 py-12">
          <ScopeOwnerFactsError error={ownerError} onRetry={retryOwner} />
        </div>
      ) : (
        <ContentLoadingState />
      )
    ) : artifactRequest && htmlAppPending ? (
      <ContentLoadingState />
    ) : artifactRequest && activeSpace && selectionSpaceId ? (
      <ArtifactSurface
        request={artifactRequest}
        renderPageSurface={(layout) =>
          owner ? (
            <PageScopeSurface
              {...layout}
              owner={owner}
              sessionKey={artifactRequest.sessionKey}
            />
          ) : null
        }
        // Only documents and media hand over their elements; their Changes
        // are those of that one file.
        renderMainHeader={(header) => (
          <PublishMainHeader
            {...header}
            changes={fileChangesTarget({
              spacePath: activeSpace.path,
              projectPath: activeRootPath,
              sessionKey: artifactRequest.sessionKey,
              path: artifactRequest.intent.target.path,
            })}
          />
        )}
        spacePath={activeSpace.path}
        projectPath={activeRootPath}
        spaceId={selectionSpaceId}
        onOpenRepositorySettings={openRepositorySettings}
        pageSessionKey={`${selectionSpaceId}:${artifactRequest.sessionKey}`}
        retainSurfaceDuringRetarget={isArtifactPathRetarget}
      />
    ) : (
      <div className="h-full" />
    );

  if (scopeOwnerRequest?.owner.kind === "space" || !selection) {
    // The catalogue includes projects open in other windows. Never pair
    // their README with this window's active project during a switch.
    const isProject = selectionSpaceId === activeRootId;
    const selectedScopeHome = scopeOwnerRequest
      ? (isProject ? rootSpaces : spaces).find(
          (space) => space.id === selectionSpaceId,
        )
      : undefined;
    if (selectedScopeHome?.status === "ready" && activeRootPath) {
      const spaceOwner = createRegisteredSpaceOwner({
        spaceId: selectedScopeHome.id,
        spacePath: selectedScopeHome.path,
        projectPath: activeRootPath,
        status: selectedScopeHome.status,
        hasSchema: selectedScopeHome.hasSchema,
        hasApp: selectedScopeHome.hasApp,
      });
      return (
        <div className="relative flex h-full flex-col overflow-hidden">
          <div className="scrollbar-hide min-h-0 min-w-0 flex-1 overflow-y-auto overflow-x-hidden">
            {selectedScopeHome.configUnreadable ? (
              <div className="px-6 pt-4">
                <SpaceConfigAlert
                  space={selectedScopeHome}
                  owner={
                    selectedScopeHome.id === activeRootId ? "project" : "space"
                  }
                />
              </div>
            ) : null}
            <ScopeSurfacePage
              key={spaceOwner.ownerKey}
              owner={spaceOwner}
              presentation="full"
              routeState={collectionRouteState}
              fallbackTitle={selectedScopeHome.name}
              fallbackIcon={selectedScopeHome.icon || null}
              openIntent={scopeOwnerRequest?.intent}
              openRequestKey={scopeOwnerRequest?.key}
            />
          </div>
          {transitionPending ? <ContentTransitionOverlay /> : null}
        </div>
      );
    }
    if (transitionPending) return <ContentLoadingState />;
    if (scopeOwnerRequest) {
      return (
        <ScopeHomeUnavailable space={selectedScopeHome} isProject={isProject} />
      );
    }
    return (
      <div className="flex h-full flex-col overflow-hidden">
        <div className="min-h-0 flex-1 overflow-hidden">
          <EmptyProjectState />
        </div>
      </div>
    );
  }

  return (
    <div className="relative flex h-full flex-col overflow-hidden">
      <div className="scrollbar-hide min-h-0 min-w-0 flex-1 overflow-y-auto overflow-x-hidden">
        {activeContent}
      </div>
      {transitionPending ? <ContentTransitionOverlay /> : null}
    </div>
  );
}

function ContentTransitionOverlay() {
  return (
    <div
      className="absolute inset-0 flex flex-col gap-4 bg-background/90 px-8 py-12"
      aria-label={m.artifact_open_loading()}
      aria-live="polite"
    >
      <Skeleton className="h-8 w-1/3" />
      <Skeleton className="h-4 w-2/3" />
      <Skeleton className="mt-4 h-64 w-full" />
    </div>
  );
}

function ContentLoadingState() {
  return (
    <div
      className="flex min-h-full flex-col gap-4 px-8 py-12"
      aria-label={m.artifact_open_loading()}
    >
      <Skeleton className="h-8 w-1/3" />
      <Skeleton className="h-4 w-2/3" />
      <Skeleton className="mt-4 h-64 w-full" />
    </div>
  );
}

function collectionOwnerPath(path: string) {
  return path.replaceAll("\\", "/").replace(/\/readme\.md$/i, "");
}

function ScopeHomeUnavailable({
  space,
  isProject,
}: {
  space: SpaceInfo | undefined;
  isProject: boolean;
}) {
  let title = m.scope_home_unavailable();
  let description = m.scope_home_reopen();
  if (space && space.status !== "ready") {
    if (isProject) {
      title =
        space.projectRestriction === "unverified"
          ? m.home_project_unverified()
          : space.status === "missing"
            ? m.home_project_missing()
            : m.home_project_broken();
    } else {
      title = m.scope_home_missing_folder({ name: space.name });
      description =
        space.status === "missing"
          ? m.scope_home_clone_space()
          : m.scope_home_restore_folder();
    }
  }
  return (
    <Empty className="h-full border-0" role="status">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          {space?.icon ? <span>{space.icon}</span> : <FileText />}
        </EmptyMedia>
        <EmptyTitle>{title}</EmptyTitle>
        <EmptyDescription>{description}</EmptyDescription>
      </EmptyHeader>
    </Empty>
  );
}
