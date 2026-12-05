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
