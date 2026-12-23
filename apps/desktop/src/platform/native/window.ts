import { getCurrentWindow } from "@tauri-apps/api/window";
import { invokeCommand } from "./invoke";

const TRAFFIC_LIGHT_INSET_EVENT = "native-window:traffic-light-inset";

export function setCurrentAppWindowTitle(title: string): Promise<void> {
  return invokeCommand<void>("set_current_window_title", { title });
}

export function isCurrentAppWindowFullscreen(): Promise<boolean> {
  return getCurrentWindow().isFullscreen();
}

export function listenCurrentAppWindowTrafficLightInset(
  listener: (reserved: boolean) => void,
) {
  return getCurrentWindow().listen<boolean>(
    TRAFFIC_LIGHT_INSET_EVENT,
    (event) => listener(event.payload),
  );
}

/** Listens only to events emitted to this window. */
export function listenCurrentAppWindowEvent<T>(
  event: string,
  listener: (payload: T) => void,
) {
  return getCurrentWindow().listen<T>(event, (received) =>
    listener(received.payload),
  );
}

/** Subscribe before taking a launch request so an activation during startup
 * cannot fall between the initial read and the current window's listener. */
export function watchServerSettingsRequests(open: () => void) {
  let disposed = false;
  const receive = async () => {
    if (disposed) return;
    try {
      if (await invokeCommand<boolean>("take_server_settings_request")) open();
    } catch (error) {
      console.warn("Could not read the server settings request", error);
    }
  };
  const listener = listenCurrentAppWindowEvent(
    "app-windows:server-settings",
    receive,
  );
  void listener.then(receive, (error) => {
    console.warn("Could not subscribe to server settings requests", error);
  });
  return () => {
    disposed = true;
    void listener.then(
      (stop) => stop(),
      () => {},
    );
  };
}

/** The native host enables this callback only in the prepared client placement. */
export async function registerWindowCloseGuard(
  guard: (attempt: number) => Promise<void>,
): Promise<() => void> {
  const listen = await listenCurrentAppWindowEvent<number>(
    "app-windows:close-guard",
    (attempt) => {
      void guard(attempt).catch((error) =>
        console.warn("Window close guard failed:", error),
      );
    },
  );
  try {
    await invokeCommand<void>("register_window_close_guard");
    return listen;
  } catch (error) {
    listen();
    throw error;
  }
}

export function completeWindowCloseGuard(attempt: number, allowed: boolean) {
  return invokeCommand<void>("complete_window_close_guard", {
    attempt,
    allowed,
  });
}

export interface WindowQuitTicket {
  attempt: number;
  registration: string;
}

/** The registration id belongs to this renderer, never to a reused label.
 * Install both event listeners before registering with the native barrier. */
export async function registerWindowQuitGuard(
  registration: string,
  begin: (ticket: WindowQuitTicket) => void,
  end: (ticket: WindowQuitTicket) => void,
): Promise<() => Promise<void>> {
  const unlistenBegin = await listenCurrentAppWindowEvent<WindowQuitTicket>(
    "app-windows:quit-guard",
    begin,
  );
  let unlistenEnd: (() => void) | undefined;
  const cleanup = () => {
    unlistenBegin();
    unlistenEnd?.();
  };
  try {
    unlistenEnd = await listenCurrentAppWindowEvent<WindowQuitTicket>(
      "app-windows:quit-guard-ended",
      end,
    );
    const enabled = await invokeCommand<boolean>("register_window_quit_guard", {
      registration,
    });
    if (!enabled) {
      cleanup();
      return async () => {};
    }
    return async () => {
      await invokeCommand<void>("unregister_window_quit_guard", {
        registration,
      });
      cleanup();
    };
  } catch (error) {
    cleanup();
    throw error;
  }
}

export function completeWindowQuitGuard(
  ticket: WindowQuitTicket,
  ready: boolean,
) {
  return invokeCommand<void>("complete_window_quit_guard", {
    ...ticket,
    ready,
  });
}

export function windowQuitGuardStatus(
  ticket: WindowQuitTicket,
  waiting: boolean,
) {
  return invokeCommand<boolean>("window_quit_guard_status", {
    ...ticket,
    waiting,
  });
}
