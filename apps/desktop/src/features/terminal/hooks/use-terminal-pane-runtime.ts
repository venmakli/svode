import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import {
  resizeTerminal,
  writeTerminal,
} from "@/features/terminal/api/terminal";
import { isTerminalToggleShortcut } from "@/features/terminal/lib/is-terminal-toggle-shortcut";
import {
  attachTerminalView,
  type TerminalViewAttachment,
} from "@/features/terminal/lib/output-bus";
import { panelConnection, subscribePanelConnection } from "../lib/panel-output";
import { reportPaneSize } from "@/features/terminal/lib/pane-size-handoff";
import type { TerminalTab } from "@/features/terminal/model/types";
import { useTerminalDrop } from "@/features/terminal/hooks/use-terminal-drop";

interface UseTerminalPaneRuntimeOptions {
  tab: TerminalTab;
  active: boolean;
  panelOpen: boolean;
  /** Focus the terminal when it attaches or becomes active; true by default. */
  autoFocus?: boolean;
  /** Focuses the visible terminal whenever this number changes. */
  focusRequest?: number;
  requiresAttachment?: boolean;
}

type Disposable = { dispose: () => void };
interface FitRequestOptions {
  focus?: boolean;
  scrollToBottom?: boolean;
}

const SHIFT_ENTER_SEQUENCE = "\x1b[13;2u";
const STABILIZED_FIT_DELAYS_MS = [50, 150];

function readCssVar(name: string): string {
  return getComputedStyle(document.documentElement)
    .getPropertyValue(name)
    .trim();
}

function terminalTheme() {
  return {
    background: readCssVar("--background"),
    foreground: readCssVar("--foreground"),
    cursor: readCssVar("--foreground"),
    selectionBackground: readCssVar("--accent"),
    selectionForeground: readCssVar("--accent-foreground"),
  };
}

export function useTerminalPaneRuntime({
  tab,
  active,
  panelOpen,
  autoFocus = true,
  focusRequest = 0,
  requiresAttachment = false,
}: UseTerminalPaneRuntimeOptions) {
  const containerRef = useRef<HTMLDivElement>(null);
  const terminalRef = useRef<Terminal | null>(null);
  const fitAddonRef = useRef<FitAddon | null>(null);
  const tabIdRef = useRef(tab.id);
  const ptyIdRef = useRef<string | null>(tab.ptyId);
  const viewAttachmentRef = useRef<TerminalViewAttachment | null>(null);
  const activeRef = useRef(active);
  const autoFocusRef = useRef(autoFocus);
  const panelOpenRef = useRef(panelOpen);
  const fitFrameRef = useRef<number | null>(null);
  const fitTimerRefs = useRef<number[]>([]);
  const pendingFitOptionsRef = useRef<Required<FitRequestOptions>>({
    focus: false,
    scrollToBottom: false,
  });
  const firstWriteParsedFitRef = useRef(false);

  useEffect(() => {
    tabIdRef.current = tab.id;
  }, [tab.id]);

  useEffect(() => {
    ptyIdRef.current = tab.ptyId;
  }, [tab.ptyId]);

  const connection = useSyncExternalStore(
    useCallback(
      (listener: () => void) => subscribePanelConnection(tab.ptyId, listener),
      [tab.ptyId],
    ),
    useCallback(() => panelConnection(tab.ptyId), [tab.ptyId]),
  );

  const acceptsInput = useCallback(() => {
    const ptyId = ptyIdRef.current;
    if (!ptyId || !viewAttachmentRef.current?.acceptsInput()) return false;
    const panel = panelConnection(ptyId);
    return panel
      ? panel.phase === "connected" && panel.writable
      : !requiresAttachment;
  }, [requiresAttachment]);
  const syncSize = useCallback(() => {
    const terminal = terminalRef.current;
    const ptyId = ptyIdRef.current;
    if (!ptyId || !terminal || !acceptsInput()) return;
    void resizeTerminal(ptyId, terminal.cols, terminal.rows).catch((error) => {
      console.warn("Failed to resize terminal:", error);
    });
  }, [acceptsInput]);

  useEffect(() => {
    activeRef.current = active;
    panelOpenRef.current = panelOpen;
    autoFocusRef.current = autoFocus;
  }, [active, autoFocus, panelOpen]);

  const terminalVisible =
    tab.status === "spawning" ||
    tab.status === "ready" ||
    tab.status === "exited";
  const { dropOverlay, dropHandlers } = useTerminalDrop({
    containerRef,
    terminalRef,
    ptyId: tab.ptyId,
    enabled:
      tab.status === "ready" &&
      active &&
      panelOpen &&
      (connection ? connection.writable : !requiresAttachment),
  });

  const fitTerminal = useCallback((options: FitRequestOptions = {}) => {
    const container = containerRef.current;
    const fitAddon = fitAddonRef.current;
    const terminal = terminalRef.current;
    if (!container || !fitAddon || !terminal) return;
    if (container.clientWidth <= 0 || container.clientHeight <= 0) return;

    fitAddon.fit();
    reportPaneSize(tabIdRef.current, {
      cols: terminal.cols,
      rows: terminal.rows,
    });
    if (options.scrollToBottom) terminal.scrollToBottom();
    if (options.focus && activeRef.current && panelOpenRef.current) {
      terminal.focus();
    }
  }, []);

  const requestTerminalFit = useCallback(
    (options: FitRequestOptions = {}) => {
      pendingFitOptionsRef.current = {
        focus: pendingFitOptionsRef.current.focus || Boolean(options.focus),
        scrollToBottom:
          pendingFitOptionsRef.current.scrollToBottom ||
          Boolean(options.scrollToBottom),
      };

      if (fitFrameRef.current !== null) return;
      fitFrameRef.current = window.requestAnimationFrame(() => {
        fitFrameRef.current = null;
        const nextOptions = pendingFitOptionsRef.current;
        pendingFitOptionsRef.current = {
          focus: false,
          scrollToBottom: false,
        };
        fitTerminal(nextOptions);
      });
    },
    [fitTerminal],
  );

  const scheduleStabilizedFit = useCallback(
    (options: FitRequestOptions = {}) => {
      requestTerminalFit(options);
      STABILIZED_FIT_DELAYS_MS.forEach((delay) => {
        const timerId = window.setTimeout(() => {
          requestTerminalFit(options);
        }, delay);
        fitTimerRefs.current.push(timerId);
      });
    },
    [requestTerminalFit],
  );

  const cancelPendingFits = useCallback(() => {
    if (fitFrameRef.current !== null) {
      window.cancelAnimationFrame(fitFrameRef.current);
      fitFrameRef.current = null;
    }
    fitTimerRefs.current.forEach((timerId) => {
      window.clearTimeout(timerId);
    });
    fitTimerRefs.current = [];
    pendingFitOptionsRef.current = { focus: false, scrollToBottom: false };
  }, []);

  useEffect(() => cancelPendingFits, [cancelPendingFits]);

  useEffect(() => {
    if (!terminalVisible) return;
    const container = containerRef.current;
    if (!container || terminalRef.current) return;
    firstWriteParsedFitRef.current = false;

    const terminal = new Terminal({
      cursorBlink: true,
      fontFamily:
        'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace',
      fontSize: 12,
      lineHeight: 1.2,
      scrollback: 10000,
      allowProposedApi: false,
      theme: terminalTheme(),
    });
    const fitAddon = new FitAddon();
    const writeInput = (data: string) => {
      const ptyId = ptyIdRef.current;
      if (!ptyId || !acceptsInput()) return;
      void writeTerminal(ptyId, data).catch((error) => {
        console.warn("Failed to write terminal input:", error);
      });
    };

    terminal.attachCustomKeyEventHandler((event) => {
      // Leave the terminal toggle to the shell shortcut handler.
      if (isTerminalToggleShortcut(event)) return false;
      if (
        event.type === "keydown" &&
        event.key === "Enter" &&
        event.shiftKey &&
        !event.altKey &&
        !event.ctrlKey &&
        !event.metaKey
      ) {
        event.preventDefault();
        event.stopPropagation();
        writeInput(SHIFT_ENTER_SEQUENCE);
        return false;
      }

      return true;
    });

    const disposables: Disposable[] = [
      terminal.onData((data) => {
        writeInput(data);
      }),
      terminal.onBinary((data) => {
        const ptyId = ptyIdRef.current;
        if (!ptyId || !acceptsInput()) return;
        void writeTerminal(ptyId, data).catch((error) => {
          console.warn("Failed to write terminal binary input:", error);
        });
      }),
      terminal.onResize(({ cols, rows }) => {
        const ptyId = ptyIdRef.current;
        if (!ptyId || !acceptsInput()) return;
        void resizeTerminal(ptyId, cols, rows).catch((error) => {
          console.warn("Failed to resize terminal:", error);
        });
      }),
      terminal.onWriteParsed(() => {
        if (firstWriteParsedFitRef.current) return;
        firstWriteParsedFitRef.current = true;
        scheduleStabilizedFit({ scrollToBottom: true });
      }),
    ];

    terminal.loadAddon(fitAddon);
    terminal.open(container);
    terminalRef.current = terminal;
    fitAddonRef.current = fitAddon;

    scheduleStabilizedFit({
      focus: autoFocusRef.current,
      scrollToBottom: true,
    });

    return () => {
      cancelPendingFits();
      disposables.forEach((disposable) => disposable.dispose());
      terminal.dispose();
      terminalRef.current = null;
      fitAddonRef.current = null;
    };
  }, [acceptsInput, cancelPendingFits, scheduleStabilizedFit, terminalVisible]);

  useEffect(() => {
    const terminal = terminalRef.current;
    if (!tab.ptyId || !terminalVisible || !terminal) return;
    const attachment = attachTerminalView(
      tab.ptyId,
      {
        write: (data, onProcessed) => terminal.write(data, onProcessed),
      },
      syncSize,
    );
    viewAttachmentRef.current = attachment;
    syncSize();
    return () => {
      attachment.detach();
      if (viewAttachmentRef.current === attachment) {
        viewAttachmentRef.current = null;
      }
    };
  }, [tab.ptyId, terminalVisible, syncSize]);

  useEffect(() => {
    if (!connection?.writable) return;
    syncSize();
    if (active && panelOpen) scheduleStabilizedFit({ focus: true });
  }, [
    connection?.writable,
    active,
    panelOpen,
    syncSize,
    scheduleStabilizedFit,
  ]);

  useEffect(() => {
    const updateTheme = () => {
      if (terminalRef.current) {
        terminalRef.current.options.theme = terminalTheme();
      }
    };
    updateTheme();

    const observer = new MutationObserver(updateTheme);
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class", "style"],
    });
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!active || !panelOpen) return;
    scheduleStabilizedFit({
      focus: autoFocus,
      scrollToBottom: true,
    });
  }, [active, autoFocus, panelOpen, scheduleStabilizedFit]);

  useEffect(() => {
    if (!focusRequest || !activeRef.current || !panelOpenRef.current) return;
    scheduleStabilizedFit({ focus: true });
  }, [focusRequest, scheduleStabilizedFit]);

  useEffect(() => {
    if (!active || !panelOpen) return;
    const container = containerRef.current;
    if (!container) return;

    const resizeObserver = new ResizeObserver(() => {
      requestTerminalFit({ scrollToBottom: true });
    });
    resizeObserver.observe(container);
    return () => resizeObserver.disconnect();
  }, [active, panelOpen, requestTerminalFit]);

  return {
    containerRef,
    terminalVisible,
    dropOverlay,
    dropHandlers,
    connection,
  };
}
