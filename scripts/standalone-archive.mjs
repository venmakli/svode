#!/usr/bin/env node
// Build an archive of the native standalone runtime and its plugin payload.
//
//   svode-<version>-<target triple>/
//     bin/svode, bin/svode-mcp, bin/svode-lfs, bin/svode-launcher, bin/svode-remote-agent
//     plugins/svode/
//
// usage: node scripts/standalone-archive.mjs <bin dir> <out dir>
// Prints the archive path. Writes a SHA-256 record beside the archive for the
// release build to embed in Desktop before either artifact is distributed.

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  createReadStream,
  existsSync,
  mkdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import {
  buildPayload,
  checkPayload,
  productVersion,
} from "./plugin-payload.mjs";

const VERSIONED = ["svode", "svode-mcp", "svode-launcher", "svode-remote-agent"];
const RUNTIME = [...VERSIONED, "svode-lfs"];
const [binDir, outDir] = process.argv.slice(2).map((arg) => resolve(arg));
if (!binDir || !outDir) {
  console.error(
    "usage: node scripts/standalone-archive.mjs <bin dir> <out dir>",
  );
  process.exit(2);
}

const version = productVersion();
for (const bin of VERSIONED) {
  const reported = execFileSync(join(binDir, bin), ["--version"], {
    encoding: "utf8",
  })
    .trim()
    .split(/\s+/)
    .pop();
  if (reported !== version) {
    throw new Error(
      `${bin} reports ${reported}, the product version is ${version}`,
    );
  }
}

const triple = execFileSync("rustc", ["-vV"], { encoding: "utf8" })
  .match(/^host:\s*(.+)$/m)[1]
  .trim();
const name = `svode-${version}-${triple}`;
const stage = join(outDir, name);
rmSync(stage, { recursive: true, force: true });
mkdirSync(join(stage, "bin"), { recursive: true });
for (const bin of RUNTIME) {
  const source = join(binDir, bin);
  if (!existsSync(source)) throw new Error(`missing runtime binary ${source}`);
  copyFileSync(source, join(stage, "bin", bin));
  chmodSync(join(stage, "bin", bin), 0o755);
}
buildPayload(join(stage, "plugins/svode"));
checkPayload(join(stage, "plugins/svode"), version);

const archive = join(outDir, `${name}.tar.gz`);
// No AppleDouble `._*` entries from macOS tar.
execFileSync("tar", ["-czf", archive, "-C", outDir, name], {
  env: { ...process.env, COPYFILE_DISABLE: "1" },
});
rmSync(stage, { recursive: true, force: true });
const hash = createHash("sha256");
for await (const chunk of createReadStream(archive)) hash.update(chunk);
writeFileSync(
  `${archive}.sha256.json`,
  `${JSON.stringify({ version, target: triple, sha256: hash.digest("hex") })}\n`,
);
console.log(archive);
