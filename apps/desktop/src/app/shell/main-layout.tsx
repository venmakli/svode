import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type {
  ComponentProps,
  CSSProperties,
  ReactNode,
  RefObject,
} from "react";
import { useNavigate } from "@tanstack/react-router";
import type { PanelImperativeHandle } from "react-resizable-panels";
import {
  SidebarProvider,
  SidebarInset,
  useSidebar,
} from "@/components/ui/sidebar";
import {
  ResizableHandle,
  ResizablePanel,
  ResizablePanelGroup,
} from "@/components/ui/resizable";
import { requestComposerFocus } from "@/features/agent-sessions";
import { StartupTarget } from "../startup";
import { useKeyboardShortcuts } from "./hooks/use-keyboard-shortcuts";
import { useVersionGroupClosing } from "./hooks/use-version-group-closing";
import { ShellChrome, WindowHeader } from "./window-header";
import {
  SpaceCommandPalette,
  useOpenCommandPalette,
} from "@/features/search/app-shell";
import {
  TerminalPanelHost,
  TerminalPanelToggle,
  useNewSpaceTerminal,
} from "@/features/terminal";
import { setActiveContentShown } from "@/features/artifact";
import { useSpace, useSpaceActions } from "@/features/space";
import { SpaceConfigChanges } from "./space-config-changes";
import { ConflictFileChanges } from "./conflict-file-changes";
import { AgentRequestsHost } from "./agent-requests-host";
import {
  SpaceConfigRecheck,
  SpaceFileWatcher,
  SpaceSidebar,
} from "@/features/space/app-shell";
import { SpaceGitWatcher, useAppGitFocus } from "@/features/git/app-shell";
import { useGlobalIdentity } from "@/features/identity";
import {
  UserEditScope,
  useNavigationStateLifecycle,
} from "@/features/navigation";
import { type AppSettingsSection } from "@/features/settings";
import { UserSettingsFooter } from "./user-settings-footer";
import { HomeSidebar, useHomeProjectScopes } from "@/features/home";
import { setCurrentAppWindowTitle } from "@/platform/native/window";
import {
  SHELL_SIDEBAR_WIDTH_DEFAULT,
  SHELL_SIDEBAR_WIDTH_MAX,
  SHELL_SIDEBAR_WIDTH_MIN,
  useShellStore,
  type MainSurface,
} from "./model";
import {
  GraphSurface,
  SessionDraftSurface,
  SessionSurface,
} from "./main-surfaces";
import { ActiveSpaceContent } from "./active-space-content";
import { AgentSessionCatalogHost } from "./agent-session-catalog-host";
import { ChatAttachmentPeekProvider } from "./chat-attachment-peek";
import { ChatChangesWindowProvider } from "./chat-changes-window";
import {
  AgentSessionPeekHost,
  useShowStartedSessionInMainArea,
  useStartSessionInPeek,
} from "./agent-session-peek-host";
import { NewSessionSidebarRow } from "./new-session-sidebar-row";
import { AllProjectsSidebarRow } from "./all-projects-sidebar-row";
import { useOpenSessionRoutine } from "./open-session-routine";
import { NowSidebarSection } from "./now-sidebar-section";
import { NowOrderTracker } from "./now-rows";
import { NavigationItemSources } from "./navigation-item-sources";
import { HomeProjectItems } from "./home-project-items";
import { PinnedSidebarSection } from "./pinned-sidebar-section";
import { useKeepEditedObjects } from "./working-set";
import { passNavigationGuards } from "./navigation-guards";
import { cn } from "@/shared/lib/utils";
import { shortcutLabel } from "@/shared/lib/shortcut-description";
import { searchShortcut } from "./model/shortcut-descriptions";
import { ShellViewContext, useShellView, type ShellView } from "./shell-view";
import {
  HomeEntry,
  HomeMainPlaceholder,
  useHomeDraftSpaceChoices,
  useProjectWindowRequests,
  useStartHomeChat,
} from "./home-workspace";
import { HomeSearch, useOpenHomeProjectSearch } from "./home-search";

type SidebarProviderStyle = CSSProperties & {
  "--sidebar-width": string;
};

interface ShellLayoutContentProps {
  projectScopes: ReadonlyMap<string, string>;
  sidebarProviderRef: RefObject<HTMLDivElement | null>;
  identityName: string | null;
  identityEmail: string | null;
  mainSurface: MainSurface;
  onActivateContent: () => void;
  onBeforeNavigation: () => Promise<boolean>;
  onOpenSearch: () => void;
  onOpenAppSettings: (section?: AppSettingsSection) => void;
}

interface DesktopResizableShellProps {
  sidebarProviderRef: RefObject<HTMLDivElement | null>;
  sidebar: ReactNode;
  mainSurface: MainSurface;
  onBeforeNavigation: () => Promise<boolean>;
}

/**
 * The shell of a window: the Space of the active project, or Home with the
 * projects in its sidebar.
 */
export function MainLayout({ view = "space" }: { view?: ShellView }) {
  return (
    <ShellViewContext.Provider value={view}>
      <SpaceFileWatcher />
      <MainLayoutRuntime view={view} />
    </ShellViewContext.Provider>
  );
}

function MainLayoutRuntime({ view }: { view: ShellView }) {
  const navigate = useNavigate();
  useKeyboardShortcuts();
  useKeepEditedObjects();
  useAppGitFocus();
  useVersionGroupClosing();
  const {
    activeRootIcon,
    activeRootId,
    activeRootName,
    activeRootPath,
    explicitHome,
    spaces,
  } = useSpace();
  const { getWindowOpenIntent, openRoot } = useSpaceActions();
  // Pinned Spaces and their artifacts are resolved again when the registered
  // Spaces or their display change.
  const navigationSpacesKey = useMemo(
    () =>
      JSON.stringify([
        activeRootName,
        activeRootIcon,
        spaces.map((space) => [space.id, space.status, space.name, space.icon]),
      ]),
    [activeRootIcon, activeRootName, spaces],
  );
  const projectScopes = useHomeProjectScopes();
  useNavigationStateLifecycle(
    activeRootPath,
    navigationSpacesKey,
    activeRootId ? projectScopes.get(activeRootId) : undefined,
  );
  const identity = useGlobalIdentity();
  const identityName = identity?.name ?? null;
  const identityEmail = identity?.email ?? null;
  const openAppSettings = useShellStore((state) => state.openAppSettings);
  const mainSurface = useShellStore((state) => state.mainSurface);
  const openContentSurface = useShellStore((state) => state.openContentSurface);
  useProjectWindowRequests(openContentSurface);
  const openGraphSurface = useShellStore((state) => state.openGraphSurface);
  const sidebarWidth = useShellStore((state) => state.sidebarWidth);
  const setCommandPaletteOpen = useOpenCommandPalette();
  const bootstrapAttempted = useRef(false);
  const sidebarProviderRef = useRef<HTMLDivElement | null>(null);
  const sidebarProviderStyle = useMemo<SidebarProviderStyle>(
    () => ({
      "--sidebar-width": `${sidebarWidth}px`,
    }),
    [sidebarWidth],
  );
  // The tree highlights the selected artifact only while the main area
  // shows it; a session or the Graph there hides the highlight.
  useEffect(() => {
    setActiveContentShown(mainSurface === "content");
  }, [mainSurface]);

  useEffect(() => {
    const title =
      view === "space" && activeRootName
        ? `${activeRootName} - Svode`
        : "Svode";
    void setCurrentAppWindowTitle(title).catch((err) =>
      console.warn("set window title failed:", err),
    );
  }, [activeRootName, view]);

  useEffect(() => {
    if (view === "home" || activeRootId || bootstrapAttempted.current) return;
    bootstrapAttempted.current = true;

    (async () => {
      if (explicitHome) {
        navigate({ to: "/" });
        return;
      }

      const intent = await getWindowOpenIntent();
      const opened =
        intent?.kind === "project" && (await openRoot(intent.projectId));
      if (!opened) {
        navigate({ to: "/" });
      }
    })();
  }, [
    activeRootId,
    explicitHome,
    getWindowOpenIntent,
    navigate,
    openRoot,
    view,
  ]);

  if (view === "space" && !activeRootId) {
    return <div className="h-dvh bg-background" />;
  }

  return (
    <SidebarProvider
      ref={sidebarProviderRef}
      style={sidebarProviderStyle}
      className="relative min-h-0 h-dvh overflow-hidden bg-sidebar"
    >
      <StartupTarget />
      <ChatAttachmentPeekProvider>
        <ChatChangesWindowProvider>
          <ShellLayoutContent
            projectScopes={projectScopes}
            sidebarProviderRef={sidebarProviderRef}
            identityName={identityName}
            identityEmail={identityEmail}
            mainSurface={mainSurface}
            onActivateContent={openContentSurface}
            onBeforeNavigation={passNavigationGuards}
            onOpenSearch={() => setCommandPaletteOpen(true)}
            onOpenAppSettings={openAppSettings}
          />
          <AgentSessionCatalogHost projectPath={activeRootPath} />
          <AgentSessionPeekHost />
          {view === "home" && <HomeEntry />}
        </ChatChangesWindowProvider>
      </ChatAttachmentPeekProvider>
      <SpaceConfigRecheck />
      <SpaceConfigChanges />
      <ConflictFileChanges />
      <AgentRequestsHost />
      {activeRootPath && <SpaceGitWatcher spacePath={activeRootPath} />}
      {view === "space" ? (
        <SpaceCommandPalette
          onBeforeNavigation={passNavigationGuards}
          onAfterNavigation={openContentSurface}
          onOpenGraph={openGraphSurface}
        />
      ) : (
        <HomeSearch onActivateContent={openContentSurface} />
      )}
    </SidebarProvider>
  );
}

function ShellLayoutContent({
  projectScopes,
  sidebarProviderRef,
  identityName,
  identityEmail,
  mainSurface,
  onActivateContent,
  onBeforeNavigation,
  onOpenSearch,
  onOpenAppSettings,
}: ShellLayoutContentProps) {
  const { state, isMobile } = useSidebar();
  const sidebarHidden = state === "collapsed";
  const useResizableSidebar = !isMobile && !sidebarHidden;
  const startSessionInPeek = useStartSessionInPeek();
  const newSpaceTerminal = useNewSpaceTerminal();
  const startHomeChat = useStartHomeChat();
  const openHomeProjectSearch = useOpenHomeProjectSearch();
  const view = useShellView();
  const userMenu = (
    <UserSettingsFooter
      identityName={identityName}
      identityEmail={identityEmail}
      onOpenProfile={() => onOpenAppSettings("git-identity")}
      onOpenSettings={() => onOpenAppSettings()}
      actions={view === "space" ? <TerminalPanelToggle /> : null}
    />
  );

  const activeId = useSpace((state) => state.activeRootId);
  const scope = activeId ? projectScopes.get(activeId) : undefined;
  const sidebar =
    view === "home" ? (
      <HomeSidebar
        userMenu={userMenu}
        onBeforeNavigation={onBeforeNavigation}
        onActivateContent={onActivateContent}
        onStartChat={(project) => void startHomeChat(project)}
        onSearch={(project) => void openHomeProjectSearch(project)}
        projectItems={(project, availability) => (
          <HomeProjectItems
            scope={projectScopes.get(project.id)}
            project={project}
            availability={availability}
            onActivateContent={onActivateContent}
            onBeforeNavigation={onBeforeNavigation}
          />
        )}
      />
    ) : (
      <SpaceSidebar
        userMenu={userMenu}
        onActivateContent={onActivateContent}
        onBeforeNavigation={onBeforeNavigation}
        onOpenSearch={onOpenSearch}
        searchShortcut={shortcutLabel(searchShortcut)}
        onNewSession={startSessionInPeek}
        onNewTerminal={newSpaceTerminal}
        allProjectsItem={<AllProjectsSidebarRow />}
        newSessionItem={<NewSessionSidebarRow />}
        navigationSections={
          <>
            <PinnedSidebarSection
              onActivateContent={onActivateContent}
              onBeforeNavigation={onBeforeNavigation}
            />
            <NowSidebarSection
              onActivateContent={onActivateContent}
              onBeforeNavigation={onBeforeNavigation}
            />
          </>
        }
      />
    );

  if (!useResizableSidebar) {
    return (
      <>
        <ShellChrome />
        <NowOrderTracker scope={scope} />
        <NavigationItemSources />
        {sidebar}
        <ShellMainInset
          mainSurface={mainSurface}
          onBeforeNavigation={onBeforeNavigation}
        />
      </>
    );
  }

  return (
    <>
      <ShellChrome />
      <NowOrderTracker scope={scope} />
      <NavigationItemSources />
      <DesktopResizableShell
        sidebarProviderRef={sidebarProviderRef}
        sidebar={sidebar}
        mainSurface={mainSurface}
        onBeforeNavigation={onBeforeNavigation}
      />
    </>
  );
}

function DesktopResizableShell({
  sidebarProviderRef,
  sidebar,
  mainSurface,
  onBeforeNavigation,
}: DesktopResizableShellProps) {
  const [initialSidebarWidth] = useState(
    () => useShellStore.getState().sidebarWidth,
  );
  const liveSidebarWidthRef = useRef(initialSidebarWidth);
  const initialWidthRestoredRef = useRef(
    initialSidebarWidth === SHELL_SIDEBAR_WIDTH_DEFAULT,
  );
  const sidebarPanelRef = useRef<PanelImperativeHandle | null>(null);
  const commitSidebarWidth = useShellStore((store) => store.commitSidebarWidth);

  useLayoutEffect(() => {
    if (initialSidebarWidth === SHELL_SIDEBAR_WIDTH_DEFAULT) return;

    liveSidebarWidthRef.current = initialSidebarWidth;
    sidebarPanelRef.current?.resize(initialSidebarWidth);
    initialWidthRestoredRef.current = true;
  }, [initialSidebarWidth]);

  return (
    <ResizablePanelGroup
      id="svode-main-layout"
      orientation="horizontal"
      className="min-h-0 flex-1"
      onLayoutChanged={() => {
        if (!initialWidthRestoredRef.current) return;

        commitSidebarWidth(liveSidebarWidthRef.current);
      }}
    >
      <ResizablePanel
        id="svode-sidebar-panel"
        panelRef={sidebarPanelRef}
        className="[&_[data-slot=sidebar-container]]:transition-none [&_[data-slot=sidebar-gap]]:transition-none"
        defaultSize={SHELL_SIDEBAR_WIDTH_DEFAULT}
        minSize={SHELL_SIDEBAR_WIDTH_MIN}
        maxSize={SHELL_SIDEBAR_WIDTH_MAX}
        groupResizeBehavior="preserve-pixel-size"
        onResize={(size) => {
          if (size.inPixels > 0) {
            const sidebarWidth = Math.round(size.inPixels);
            liveSidebarWidthRef.current = sidebarWidth;
            sidebarProviderRef.current?.style.setProperty(
              "--sidebar-width",
              `${sidebarWidth}px`,
            );
          }
        }}
        style={{ overflow: "visible" }}
      >
        {sidebar}
      </ResizablePanel>
      <ResizableHandle
        aria-label="Resize sidebar"
        title="Resize sidebar"
        className="cursor-col-resize bg-transparent after:w-2 hover:bg-transparent focus-visible:ring-0 focus-visible:ring-transparent data-[separator=active]:bg-transparent data-[separator=hover]:bg-transparent"
      />
      <ResizablePanel
        id="svode-main-panel"
        minSize={360}
        style={{ overflow: "hidden" }}
      >
        <ShellMainInset
          mainSurface={mainSurface}
          resizable
          onBeforeNavigation={onBeforeNavigation}
        />
      </ResizablePanel>
    </ResizablePanelGroup>
  );
}

function ShellMainInset({
  mainSurface,
  resizable = false,
  onBeforeNavigation,
}: {
  mainSurface: MainSurface;
  resizable?: boolean;
  onBeforeNavigation: () => Promise<boolean>;
}) {
  const openSessionRoutine = useOpenSessionRoutine();
  const mainSessionTarget = useShellStore((state) => state.mainSessionTarget);
  const mainSessionOpening = useShellStore((state) => state.mainSessionOpening);
  const mainSessionDraft = useShellStore((state) => state.mainSessionDraft);
  const openAppSettings = useShellStore((state) => state.openAppSettings);
  const showStartedSession = useShowStartedSessionInMainArea();
  const mainSessionFocus = useShellStore((state) => state.mainSessionFocus);
  const mainSessionFocusTerminal = useShellStore(
    (state) => state.mainSessionFocusTerminal,
  );
  const mainSessionComposerFocus = useShellStore(
    (state) => state.mainSessionComposerFocus,
  );
  const knowledgeGraphOpenRequest = useShellStore(
    (state) => state.knowledgeGraphOpenRequest,
  );
  const openContentSurface = useShellStore((state) => state.openContentSurface);
  const view = useShellView();
  const activeRootId = useSpace((state) => state.activeRootId);

  return (
    <SidebarInset
      className={cn(
        "min-h-0 overflow-hidden [--svode-main-fixed-left:1.5rem]",
        resizable
          ? "h-full w-full [--svode-main-fixed-left:calc(var(--sidebar-width)+1.5rem)] rounded-l-xl border-l border-sidebar-border"
          : "md:peer-data-[state=expanded]:[--svode-main-fixed-left:calc(var(--sidebar-width)+1.5rem)] md:peer-data-[state=expanded]:rounded-l-xl md:peer-data-[state=expanded]:border-l md:peer-data-[state=expanded]:border-sidebar-border",
      )}
    >
      <WindowHeader />
      <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
        <div className="min-h-0 flex-1 overflow-hidden pb-6">
          {view === "home" && !activeRootId ? (
            <HomeMainPlaceholder />
          ) : mainSurface === "session" && mainSessionTarget ? (
            <SessionSurface
              target={mainSessionTarget}
              openingKey={mainSessionOpening}
              focus={mainSessionFocus}
              focusTerminal={mainSessionFocusTerminal}
              composerFocus={mainSessionComposerFocus}
              onForked={(sessionId) => {
                const current = useShellStore.getState();
                if (current.mainSurface !== "session" || current.mainSessionTarget !== mainSessionTarget ||
                    current.mainSessionOpening !== mainSessionOpening || current.sessionPeekTarget ||
                    current.sessionPeekDraft || current.settingsDestination) return;
                current.openSessionMainSurface(
                  { sessionId, launchId: null },
                  { focus: false, composerFocus: requestComposerFocus() },
                );
              }}
              onOpenRoutine={openSessionRoutine}
              onOpenAgentSettings={() => openAppSettings("providers")}
            />
          ) : mainSurface === "session" && mainSessionDraft ? (
            <MainSessionDraft
              draft={mainSessionDraft}
              onStarted={(started) =>
                showStartedSession(started, mainSessionDraft.spacePath)
              }
              onOpenAgentSettings={() => openAppSettings("providers")}
            />
          ) : mainSurface === "graph" ? (
            <GraphSurface
              openRequest={knowledgeGraphOpenRequest}
              onBeforeNavigation={onBeforeNavigation}
              onActivateContent={openContentSurface}
            />
          ) : (
            <UserEditScope mainArea>
              <ActiveSpaceContent />
            </UserEditScope>
          )}
        </div>
        {view === "space" && <TerminalPanelHost />}
      </div>
    </SidebarInset>
  );
}

/** The main area draft; on Home its composer lists the projects. */
function MainSessionDraft(
  props: Omit<ComponentProps<typeof SessionDraftSurface>, "spaceChoices">,
) {
  return useShellView() === "home" ? (
    <HomeSessionDraft {...props} />
  ) : (
    <SessionDraftSurface {...props} />
  );
}

function HomeSessionDraft(
  props: Omit<ComponentProps<typeof SessionDraftSurface>, "spaceChoices">,
) {
  const spaceChoices = useHomeDraftSpaceChoices();
  return <SessionDraftSurface {...props} spaceChoices={spaceChoices} />;
}
