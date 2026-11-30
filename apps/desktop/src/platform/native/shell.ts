import { open } from "@tauri-apps/plugin-shell";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";

export function openPath(path: string) {
  if (isRemoteCopyKey(path)) {
    return Promise.reject(new Error("The path belongs to another machine"));
  }
  return open(path);
}
