import { create } from "zustand";
import * as m from "@/paraglide/messages.js";
import type { AgentSession } from "@/platform/agent-sessions/agent-sessions-api";
import {
  killTerminal,
  listTerminals,
  type PanelTerminal,
  supportsLocalTerminalBinding,
  registerAgentTerminalSession,
  spawnTerminal,
} from "@/features/terminal/api/terminal";
import {
  restorePanelOutput,
  markPanelEnded,
  panelConnection,
  retryPanelOutput,
  stopPanelOutput,
} from "@/features/terminal/lib/panel-output";
import { waitForPaneSize } from "@/features/terminal/lib/pane-size-handoff";
import {
  createInvalidationGuard,
  createLatestTaskQueue,
} from "@/features/terminal/lib/agent-session-sync";
import {
  applyAgentSessionsToTabs,
  findMatchingAgentSessionForShellTab,
  targetToShellTab,
} from "@/features/terminal/model/agent-session-tabs";
import type {
  TerminalTab,
  TerminalTarget,
} from "@/features/terminal/model/types";

const DEFAULT_COLS = 80;
const DEFAULT_ROWS = 24;
const PANE_SIZE_TIMEOUT_MS = 500;
const DEFAULT_PANEL_RATIO = 0.38;
const MIN_PANEL_RATIO = 0.22;
const MAX_PANEL_RATIO = 0.72;

interface TerminalState {
  panelOpen: boolean;
  projectPath: string | null;
  switchProject: (projectPath: string | null) => Promise<void>;
  refreshProjectTerminals: () => Promise<void>;
  retryTabAttachment: (tabId: string) => Promise<void>;
  panelRatio: number;
  tabs: TerminalTab[];
  activeTabId: string | null;
  /** The tab whose terminal should take focus, renewed on every request. */
  focusRequest: { tabId: string; seq: number } | null;
  openPanel: () => void;
  closePanel: () => void;
  togglePanel: (initialTarget: TerminalTarget | null) => Promise<void>;
  setPanelRatio: (ratio: number) => void;
  createTab: (target: TerminalTarget) => Promise<void>;
  closeTab: (tabId: string) => Promise<void>;
  closeAllTabs: () => void;
  syncAgentSessionTabs: (sessions: AgentSession[]) => Promise<void>;
  setActiveTab: (tabId: string) => void;
  /** Opens the panel on the tab of this PTY and focuses its terminal. */
  showTabForPty: (ptyId: string) => void;
  markExited: (ptyId: string) => void;
}

function createRuntimeId(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return crypto.randomUUID();
  }
  return `${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

function clampPanelRatio(ratio: number): number {
  return Math.min(MAX_PANEL_RATIO, Math.max(MIN_PANEL_RATIO, ratio));
}

function nextActiveTabId(
  tabs: TerminalTab[],
  closingId: string,
): string | null {
  const index = tabs.findIndex((tab) => tab.id === closingId);
  const remaining = tabs.filter((tab) => tab.id !== closingId);
  if (remaining.length === 0) return null;
  return (
    remaining[Math.min(index, remaining.length - 1)]?.id ?? remaining[0].id
  );
}

function disposeTerminalSession(ptyId: string, label: string): void {
  stopPanelOutput(ptyId);
  killTerminal(ptyId).catch((error) => {
    console.warn(`Failed to kill ${label}:`, error);
  });
}

const terminalTabSyncInvalidation = createInvalidationGuard();
const agentSessionSyncQueue = createLatestTaskQueue<void>();

// Window presentation lifetime only; the host is the registry of terminals.
let projectEpoch = 0;
let projectLoading: Promise<void> | null = null;
let projectListed = false;
let projectRefreshing = false;
const loadingPtys = new Set<string>();

function terminalError(error: unknown) {
  if (error instanceof Error) return error.message;
  if (error && typeof error === "object" && "message" in error)
    return String(error.message);
  return String(error ?? "Terminal operation failed");
}

async function restoreListedTab(
  session: PanelTerminal,
  projectPath: string,
  epoch: number,
  get: () => TerminalState,
): Promise<TerminalTab> {
  loadingPtys.add(session.ptyId);
  let status: TerminalTab["status"];
  let error: string | null = null;
  try {
    const live = await restorePanelOutput(session.ptyId, () =>
      get().markExited(session.ptyId),
    );
    status =
      live && panelConnection(session.ptyId)?.phase !== "exited"
        ? "ready"
        : "exited";
  } catch (cause) {
    status = "error";
    error = terminalError(cause);
  } finally {
    if (projectEpoch === epoch) loadingPtys.delete(session.ptyId);
  }
  return {
    id: session.ptyId,
    title: session.name,
    cwd: session.cwd,
    scope: session.spaceId === null ? "project" : "space",
    scopeId: session.spaceId ?? projectPath,
    ptyId: session.ptyId,
    status,
    error,
    createdAt: session.createdAt,
  };
}

export const useTerminalStore = create<TerminalState>((set, get) => ({
  panelOpen: false,
  projectPath: null,
  panelRatio: DEFAULT_PANEL_RATIO,
  tabs: [],
  activeTabId: null,
  focusRequest: null,

  switchProject: (projectPath) => {
    const sameProject = get().projectPath === projectPath;
    if (sameProject && (projectLoading || projectListed || !projectPath))
      return projectLoading ?? Promise.resolve();
    const keepPanelOpen = sameProject && get().panelOpen;
    const epoch = ++projectEpoch;
    projectListed = false;
    projectRefreshing = false;
    terminalTabSyncInvalidation.invalidate();
    for (const tab of get().tabs) {
      if (tab.ptyId) stopPanelOutput(tab.ptyId);
    }
    for (const id of loadingPtys) stopPanelOutput(id);
    loadingPtys.clear();
    set({
      projectPath,
      tabs: [],
      activeTabId: null,
      panelOpen: keepPanelOpen,
      focusRequest: null,
    });
    if (!projectPath) {
      projectLoading = null;
      return Promise.resolve();
    }

    const load = async () => {
      try {
        const sessions = await listTerminals(projectPath);
        if (projectEpoch !== epoch) return;
        const tabs = await Promise.all(
          sessions.map((session) =>
            restoreListedTab(session, projectPath, epoch, get),
          ),
        );
        if (projectEpoch !== epoch) return;
        projectListed = true;
        set({ tabs, activeTabId: tabs[0]?.id ?? null });
      } catch (error) {
        if (projectEpoch !== epoch) return;
        for (const id of loadingPtys) stopPanelOutput(id);
        loadingPtys.clear();
        const tabId = createRuntimeId();
        set({
          tabs: [
            {
              id: tabId,
              title: m.terminal_title(),
              cwd: projectPath,
              scope: "project",
              scopeId: projectPath,
              ptyId: null,
              status: "error",
              error: terminalError(error),
              createdAt: new Date().toISOString(),
            },
          ],
          activeTabId: tabId,
        });
      }
    };
    projectLoading = load().finally(() => {
      if (projectEpoch === epoch) projectLoading = null;
    });
    return projectLoading;
  },

  // Reconnection must enumerate the same project's registry again; preserve
  // the existing renderer/scrollback of any already attached PTY.
  refreshProjectTerminals: async () => {
    const projectPath = get().projectPath;
    if (!projectPath || projectLoading || projectRefreshing) return;
    if (!projectListed) {
      await get().switchProject(projectPath);
      return;
    }
    const epoch = projectEpoch;
    projectRefreshing = true;
    try {
      const sessions = await listTerminals(projectPath);
      if (projectEpoch !== epoch) return;
      const current = get().tabs;
      const listed = new Set(sessions.map((session) => session.ptyId));
      for (const tab of current) {
        if (
          tab.ptyId &&
          !listed.has(tab.ptyId) &&
          !loadingPtys.has(tab.ptyId)
        ) {
          markPanelEnded(tab.ptyId);
          get().markExited(tab.ptyId);
        }
      }
      const added = await Promise.all(
        sessions
          .filter(
            (session) =>
              !loadingPtys.has(session.ptyId) &&
              !current.some((tab) => tab.ptyId === session.ptyId),
          )
          .map((session) => restoreListedTab(session, projectPath, epoch, get)),
      );
      if (projectEpoch !== epoch) return;
      set((state) => {
        const tabs = [...state.tabs];
        for (const tab of added) {
          const existing = tabs.findIndex((item) => item.ptyId === tab.ptyId);
          if (existing < 0) tabs.push(tab);
          else if (tabs[existing].status === "error")
            tabs[existing] = {
              ...tabs[existing],
              status: tab.status,
              error: tab.error,
            };
        }
        return { tabs, activeTabId: state.activeTabId ?? tabs[0]?.id ?? null };
      });
      const selected = get().activeTabId;
      if (selected) await get().retryTabAttachment(selected);
    } catch (error) {
      // Do not clear existing consoles or infer an empty registry on loss.
      console.warn("Failed to refresh terminal list:", error);
    } finally {
      if (projectEpoch === epoch) projectRefreshing = false;
    }
  },

  retryTabAttachment: async (tabId) => {
    const tab = get().tabs.find((item) => item.id === tabId);
    if (!tab?.ptyId) return;
    const epoch = projectEpoch;
    try {
      const live = await retryPanelOutput(tab.ptyId);
      if (projectEpoch !== epoch || live === undefined) return;
      set((state) => ({
        tabs: state.tabs.map((item) =>
          item.id === tabId
            ? { ...item, status: live ? "ready" : "exited", error: null }
            : item,
        ),
      }));
    } catch (error) {
      if (projectEpoch !== epoch) return;
      set((state) => ({
        tabs: state.tabs.map((item) =>
          item.id === tabId ? { ...item, error: terminalError(error) } : item,
        ),
      }));
    }
  },

  openPanel: () => {
    set({ panelOpen: true });
    const selected = get().activeTabId;
    if (selected) void get().retryTabAttachment(selected);
  },

  closePanel: () => set({ panelOpen: false }),

  togglePanel: async (initialTarget) => {
    const { panelOpen, createTab } = get();
    if (panelOpen) {
      set({ panelOpen: false });
      return;
    }

    set({ panelOpen: true });
    const epoch = projectEpoch;
    await projectLoading;
    if (projectEpoch !== epoch || !get().panelOpen) return;
    const selected = get().activeTabId;
    if (selected) await get().retryTabAttachment(selected);
    if (get().tabs.length === 0 && initialTarget) {
      const projectPath = get().projectPath;
      // A failed list is not proof of an empty runtime registry.
      if (projectPath && !projectListed) {
        await get().switchProject(projectPath);
        if (
          get().projectPath !== projectPath ||
          !get().panelOpen ||
          !projectListed
        )
          return;
      }
      if (get().tabs.length === 0) await createTab(initialTarget);
    }
  },

  setPanelRatio: (ratio) => set({ panelRatio: clampPanelRatio(ratio) }),

  createTab: async (target) => {
    const projectPath = target.mcpProjectPath ?? target.path;
    if (get().projectPath === null) {
      await get().switchProject(projectPath);
    }
    if (get().projectPath !== projectPath) return;
    const epoch = projectEpoch;
    await projectLoading;
    if (projectEpoch !== epoch || get().projectPath !== projectPath) return;
    const tabId = createRuntimeId();
    const tab = targetToShellTab(tabId, target, new Date().toISOString());

    set((state) => ({
      panelOpen: true,
      tabs: [...state.tabs, tab],
      activeTabId: tabId,
    }));

    try {
      // The shell pads its first prompt to the PTY width, so a PTY wider than
      // the pane leaves a stray PROMPT_SP mark above it.
      const { cols, rows } = await waitForPaneSize(
        tabId,
        { cols: DEFAULT_COLS, rows: DEFAULT_ROWS },
        PANE_SIZE_TIMEOUT_MS,
      );
      if (!get().tabs.some((item) => item.id === tabId)) return;
      const session = await spawnTerminal(target.path, cols, rows, projectPath);
      if (projectEpoch !== epoch) return; // A switch detaches accepted work.
      if (!get().tabs.some((item) => item.id === tabId)) {
        disposeTerminalSession(session.ptyId, "orphaned terminal session");
        return;
      }
      loadingPtys.add(session.ptyId);
      let live: boolean;
      try {
        live = await restorePanelOutput(session.ptyId, () =>
          get().markExited(session.ptyId),
        );
      } catch (error) {
        if (projectEpoch !== epoch) return;
        loadingPtys.delete(session.ptyId);
        if (!get().tabs.some((item) => item.id === tabId)) {
          disposeTerminalSession(session.ptyId, "orphaned terminal session");
          return;
        }
        set((state) => ({
          tabs: state.tabs.map((item) =>
            item.id === tabId
              ? {
                  ...item,
                  ptyId: session.ptyId,
                  status: "error",
                  error: terminalError(error),
                }
              : item,
          ),
        }));
        if (get().activeTabId === tabId) await get().retryTabAttachment(tabId);
        return;
      }
      if (projectEpoch !== epoch) return;
      loadingPtys.delete(session.ptyId);
      if (!get().tabs.some((item) => item.id === tabId)) {
        disposeTerminalSession(session.ptyId, "orphaned terminal session");
        return;
      }
      set((state) => ({
        tabs: state.tabs.map((item) =>
          item.id === tabId
            ? {
                ...item,
                cwd: session.cwd,
                ptyId: session.ptyId,
                status:
                  live && panelConnection(session.ptyId)?.phase !== "exited"
                    ? "ready"
                    : "exited",
                error: null,
              }
            : item,
        ),
      }));
    } catch (error) {
      if (projectEpoch !== epoch) return;
      const message = terminalError(error);
      set((state) => ({
        tabs: state.tabs.map((item) =>
          item.id === tabId
            ? { ...item, status: "error", error: message }
            : item,
        ),
      }));
    }
  },

  closeTab: async (tabId) => {
    const tab = get().tabs.find((item) => item.id === tabId);
    if (!tab) return;
    const epoch = projectEpoch;
    terminalTabSyncInvalidation.invalidate();
    if (tab.ptyId) {
      try {
        await killTerminal(tab.ptyId);
      } catch (error) {
        if (projectEpoch !== epoch) return;
        // A lost response must not present a live remote shell as closed.
        if (get().tabs.find((item) => item.id === tabId)?.status !== "exited") {
          set((state) => ({
            tabs: state.tabs.map((item) =>
              item.id === tabId
                ? { ...item, error: terminalError(error) }
                : item,
            ),
          }));
          return;
        }
      }
      if (projectEpoch !== epoch) return;
      stopPanelOutput(tab.ptyId);
    }
    const { tabs, activeTabId } = get();
    const nextActive =
      activeTabId === tabId ? nextActiveTabId(tabs, tabId) : activeTabId;
    set((state) => ({
      tabs: state.tabs.filter((item) => item.id !== tabId),
      activeTabId: nextActive,
      panelOpen: nextActive ? state.panelOpen : false,
    }));
    if (nextActive) void get().retryTabAttachment(nextActive);
  },

  closeAllTabs: () => {
    for (const tab of get().tabs) void get().closeTab(tab.id);
  },

  syncAgentSessionTabs: (sessions) => {
    if (!supportsLocalTerminalBinding(get().projectPath))
      return Promise.resolve();
    const syncToken = terminalTabSyncInvalidation.capture();
    return agentSessionSyncQueue.run(async () => {
      if (!terminalTabSyncInvalidation.isCurrent(syncToken)) return;

      const usedSessionIds = new Set<string>();
      const linkedByTabId = new Map<string, AgentSession>();

      for (const tab of get().tabs) {
        if (!terminalTabSyncInvalidation.isCurrent(syncToken)) return;

        const match = findMatchingAgentSessionForShellTab(
          tab,
          sessions,
          usedSessionIds,
        );
        if (!match || !tab.ptyId) continue;

        try {
          await registerAgentTerminalSession({
            ptyId: tab.ptyId,
            agentSessionId: match.id,
            title: match.title,
            source: match.source,
            sourceSessionId: match.sourceSessionId,
            shellCwd: tab.cwd,
            createdAt: tab.createdAt,
          });
          usedSessionIds.add(match.id);
          linkedByTabId.set(tab.id, match);
        } catch (error) {
          console.warn("Failed to link terminal tab to agent session:", error);
        }
      }

      if (!terminalTabSyncInvalidation.isCurrent(syncToken)) return;

      set((state) => ({
        tabs: applyAgentSessionsToTabs(state.tabs, sessions, linkedByTabId),
      }));
    });
  },

  setActiveTab: (tabId) => {
    if (!get().tabs.some((tab) => tab.id === tabId)) return;
    set({ activeTabId: tabId });
    void get().retryTabAttachment(tabId);
  },

  showTabForPty: (ptyId) => {
    const tab = get().tabs.find((item) => item.ptyId === ptyId);
    if (!tab) return;
    set((state) => ({
      panelOpen: true,
      activeTabId: tab.id,
      focusRequest: {
        tabId: tab.id,
        seq: (state.focusRequest?.seq ?? 0) + 1,
      },
    }));
    void get().retryTabAttachment(tab.id);
  },

  markExited: (ptyId) => {
    terminalTabSyncInvalidation.invalidate();
    set((state) => ({
      tabs: state.tabs.map((tab) =>
        tab.ptyId === ptyId ? { ...tab, status: "exited" } : tab,
      ),
    }));
  },
}));
