import { buildSidecar } from "./sidecar.mjs";

const target = process.env.TAURI_ENV_TARGET_TRIPLE;
const windows = target
  ? target.includes("windows")
  : process.platform === "win32";
if (!windows) {
  buildSidecar({
    pkg: "svode-remote-agent",
    bin: "svode-remote-agent",
    profile: "release",
  });
}
