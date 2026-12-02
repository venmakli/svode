import { buildSidecar } from "./sidecar.mjs";

const target = process.env.TAURI_ENV_TARGET_TRIPLE;
const windows = target
  ? target.includes("windows")
  : process.platform === "win32";
if (!windows) {
  buildSidecar({
    pkg: "svode-server",
    bin: "svode-server",
    profile: "release",
  });
}
