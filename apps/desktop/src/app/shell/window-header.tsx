import { shortcutLabel } from "@/shared/lib/shortcut-description";
import { sidebarShortcut } from "./model/shortcut-descriptions";
import { ChangesControl } from "@/features/changes";
import { useLayoutEffect, useRef } from "react";
import { PanelLeft } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { useSidebar } from "@/components/ui/sidebar";
import { openScopeOwner, useActiveContentSelection } from "@/features/artifact";
import {
  getSpaceSnapshot,
  selectActiveSpacePath,
  useSpace,
} from "@/features/space";
import { openPage } from "@/features/page/navigation";
import { useTrafficLightInset } from "./hooks/use-fullscreen";
import { useShellStore } from "./model";
import { cn } from "@/shared/lib/utils";
import { GitSyncStatusWidget } from "@/features/git/app-shell";
import { ProjectConnectionControl } from "@/features/runtime-connection";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { MainBreadcrumbs } from "@/features/space/app-shell";
import { ProjectExternalOpenButton } from "@/features/external-open";
import { HomeSidebarHeader } from "@/features/home";
import { KnowledgeGraphBreadcrumb } from "@/features/knowledge";
import { ViewToolsGroup } from "@/shared/ui/view-tools-group";
import { useMainHeaderContribution } from "./main-header-contribution";
import { ProjectSwitcher } from "./project-switcher";
import { useShellView } from "./shell-view";
import { passNavigationGuards } from "./navigation-guards";
import {
  useAgentSessionChangesTarget,
  useResolvedAgentSession,
} from "@/features/agent-sessions";

function isMacPlatform() {
  if (typeof navigator === "undefined") return false;
  return (
    navigator.platform.toLowerCase().includes("mac") ||
    /macintosh|mac os x/i.test(navigator.userAgent)
  );
}

export function ShellChrome() {
  const { state, toggleSidebar } = useSidebar();
  const trafficLightInsetReserved = useTrafficLightInset();
  const chromeRef = useRef<HTMLDivElement>(null);
  const sidebarHidden = state === "collapsed";
  const isMac = isMacPlatform();
  const reserveTrafficLights = isMac && trafficLightInsetReserved;
  const sidebarShortcutLabel = shortcutLabel(sidebarShortcut);
  const view = useShellView();

  useLayoutEffect(() => {
    const node = chromeRef.current;
    const shell = node?.parentElement;
    if (!node || !shell) return;

    const updateWidth = () => {
      shell.style.setProperty(
        "--shell-chrome-width",
        `${Math.ceil(node.getBoundingClientRect().width)}px`,
      );
    };

    updateWidth();
    const observer = new ResizeObserver(updateWidth);
    observer.observe(node);

    return () => {
      observer.disconnect();
      shell.style.removeProperty("--shell-chrome-width");
    };
  }, []);

  return (
    <div
      ref={chromeRef}
      data-tauri-drag-region
      className={cn(
        "absolute left-0 top-0 z-30 flex h-[44px] min-w-0 items-center gap-1 bg-sidebar pr-2 transition-[padding-left,background-color] duration-200 ease-out motion-reduce:transition-none",
        sidebarHidden
          ? "w-max max-w-[var(--sidebar-width)]"
          : "w-[var(--sidebar-width)]",
        sidebarHidden && "bg-transparent",
        reserveTrafficLights ? "pl-[84px]" : "pl-2",
      )}
    >
      <Tooltip>
        <TooltipTrigger asChild>
          <Button variant="ghost" size="icon-sm" onClick={toggleSidebar}>
            <PanelLeft />
          </Button>
        </TooltipTrigger>
        <TooltipContent side="bottom">
          {sidebarShortcut.label()} ({sidebarShortcutLabel})
        </TooltipContent>
      </Tooltip>
      {view === "home" ? (
        <HomeSidebarHeader />
      ) : (
        <ProjectSwitcher className="min-w-0 flex-1" />
      )}
    </div>
  );
}

/**
 * The main top bar: `[breadcrumbs] ⓘ ⋯ ··· [view tools] · Changes · Git sync ·
 * Open with`. The open main surface contributes its parts through
 * `usePublishMainHeader`; the header owns their order and narrow-width
 * behavior: the breadcrumbs shrink first, then the view tools collapse.
 */
export function WindowHeader() {
  const contribution = useMainHeaderContribution();
  const { selection } = useActiveContentSelection();
  const mainSurface = useShellStore((state) => state.mainSurface);
  const mainSessionTarget = useShellStore((state) =>
    state.mainSurface === "session" ? state.mainSessionTarget : null,
  );
  const mainSession = useResolvedAgentSession(mainSessionTarget);
  const sessionChanges = useAgentSessionChangesTarget(mainSession);
  const openSpaceSettings = useShellStore((state) => state.openSpaceSettings);
  const activeRootPath = useSpace((state) => state.activeRootPath);
  const activeSpacePath = useSpace(selectActiveSpacePath);
  const { state } = useSidebar();
  const view = useShellView();

  // Home without an active project shows no project chrome.
  const projectShown = activeRootPath !== null;
  const projectIsRemote = isRemoteCopyKey(activeRootPath);
  // A surface that publishes its own breadcrumbs, such as an expanded item,
  // replaces those of the selection.
  const showBreadcrumbs =
    projectShown && mainSurface === "content" && !contribution?.breadcrumbs;
  // Git sync shows the repository of the open object: a session's own
  // Space, the active Space for everything else.
  const repositoryPath = sessionChanges?.spacePath ?? activeSpacePath;
  const sidebarHidden = state === "collapsed";
  const changesTarget = contribution?.changes;
  const objectActions = projectShown ? contribution?.objectActions : null;
  const viewTools = projectShown ? contribution?.viewTools : null;

  return (
    <header
      data-tauri-drag-region
      style={
        sidebarHidden
          ? { paddingLeft: "calc(var(--shell-chrome-width, 220px) - 1rem)" }
          : undefined
      }
      className={cn(
        "flex h-[44px] shrink-0 items-center gap-2 border-b border-transparent pr-2 transition-[padding-left] duration-200 ease-linear",
        !sidebarHidden && "pl-2",
      )}
    >
      <div
        data-main-header-object
        className="flex min-w-0 shrink-[10000] items-center gap-1 has-[[data-slot=breadcrumb]]:min-w-32"
      >
        {showBreadcrumbs && (
          <MainBreadcrumbs
            home={view === "home"}
            onBeforeNavigation={passNavigationGuards}
          />
        )}
        {projectShown && contribution?.breadcrumbs}
        {projectShown && mainSurface === "graph" && (
          <KnowledgeGraphBreadcrumb />
        )}
        {objectActions ? (
          <div className="flex shrink-0 items-center gap-1">
            {objectActions}
          </div>
        ) : null}
      </div>

      {viewTools ? (
        <ViewToolsGroup>{viewTools}</ViewToolsGroup>
      ) : (
        <div className="flex-1" />
      )}

      <div className="flex shrink-0 items-center gap-1">
        {projectShown &&
        mainSurface === "content" &&
        changesTarget?.name &&
        changesTarget.spacePath &&
        selection &&
        changesTarget.sessionKey ===
          (selection.kind === "artifact"
            ? selection.request.sessionKey
            : selection.request.key) &&
        changesTarget.spacePath === activeSpacePath ? (
          <ChangesControl
            key={
              selection?.kind === "artifact"
                ? selection.request.sessionKey
                : selection.request.key
            }
            target={changesTarget}
          />
        ) : null}
        {projectShown && sessionChanges ? (
          <ChangesControl target={sessionChanges} />
        ) : null}
        {activeRootPath && projectIsRemote && (
          <ProjectConnectionControl
            key={activeRootPath}
            projectPath={activeRootPath}
            onOpenMachineSettings={(machineId) =>
              useShellStore.getState().openAppSettings("machines", machineId)
            }
          />
        )}
        {projectShown && repositoryPath ? (
          <GitSyncStatusWidget
            repositoryPath={repositoryPath}
            activateAccess={mainSurface === "content"}
            onOpenRepositorySettings={(path) => openSpaceSettings(path, "git")}
            onOpenPage={openRepositoryPage}
            onOpenSpace={openRepositorySpace}
          />
        ) : null}
        {activeRootPath && !projectIsRemote ? (
          <ProjectExternalOpenButton
            projectPath={activeRootPath}
            objectGroup={contribution?.openWith}
          />
        ) : null}
      </div>
    </header>
  );
}

/** Open a Space of the project by its location, as the sidebar opens it. */
function openRepositorySpace(spacePath: string) {
  const spaceId = getSpaceSnapshot().spaces.find(
    (space) => space.path === spacePath,
  )?.id;
  if (!spaceId) return;
  void passNavigationGuards().then((passed) => {
    if (!passed) return;
    const { activeSpaceId, openSpace } = getSpaceSnapshot();
    useShellStore.getState().openContentSurface();
    if (spaceId !== activeSpaceId) void openSpace(spaceId);
    openScopeOwner({ kind: "space", spaceId });
  });
}

/** Open a Page by its path in a repository: the root project or a Space. */
export function openRepositoryPage({
  spacePath,
  repositoryPath,
  path,
}: {
  spacePath: string;
  repositoryPath: string;
  path: string;
}) {
  const { activeRootId, activeRootPath, activeSpaceId, spaces } =
    getSpaceSnapshot();
  // The repository identity may be the canonical path of the shown Space.
  const owner = [repositoryPath, spacePath]
    .map((candidate) =>
      candidate === activeRootPath
        ? { id: activeRootId, root: true }
        : {
            id: spaces.find((space) => space.path === candidate)?.id ?? null,
            root: false,
          },
    )
    .find((candidate) => candidate.id);
  const spaceId = owner?.id;
  if (!spaceId) return;
  void passNavigationGuards().then((passed) => {
    if (!passed) return;
    const { clearActiveSpace, openSpace } = getSpaceSnapshot();
    if (owner.root) {
      if (activeSpaceId) clearActiveSpace();
    } else if (spaceId !== activeSpaceId) void openSpace(spaceId);
    openPage(path, spaceId);
  });
}
