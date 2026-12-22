import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

export async function showInitialWindow() {
  if (!isTauri()) return;
  const window = getCurrentWindow();
  if (window.label === "main") await window.show();
}
