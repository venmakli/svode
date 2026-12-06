import { buildSidecar } from "./sidecar.mjs";

buildSidecar({
  pkg: "svode-server",
  bin: "svode-server",
  profile: "release",
});
