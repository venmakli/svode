// Native Desktop artifact evidence, not installed runtime selection. Record
// the known build-side binaries (or the signed macOS app), then compare those
// exact bytes with an installed or unpacked bundle. The checksum list uses
// the canonical installed filenames so Linux can verify it with sha256sum in
// a clean container without installing Node there.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { productVersion } from "./plugin-payload.mjs";

const versioned = ["svode", "svode-mcp", "svode-server", "svode-launcher"];
const binaries = [...versioned, "svode-lfs"];
const windows = process.platform === "win32";
const extension = windows ? ".exe" : "";

function record(directory, triple) {
  const version = productVersion();
  if (
    triple &&
    (!/^[a-zA-Z0-9_-]+$/.test(triple) || triple.includes("windows") !== windows)
  ) {
    throw new Error(`expected a native target triple, got ${triple}`);
  }

  return binaries
    .map((name) => {
      const filename = `${name}${extension}`;
      const path = join(
        directory,
        `${name}${triple ? `-${triple}` : ""}${extension}`,
      );
      const bytes = readFileSync(path);
      // check:sidecars intentionally writes non-runnable placeholders. They
      // must not pass the artifact check even for a hash-only companion.
      if (
        !bytes.length ||
        bytes.equals(
          Buffer.from(
            windows ? "@echo off\r\nexit /b 1\r\n" : "#!/bin/sh\nexit 1\n",
          ),
        )
      ) {
        throw new Error(`missing real Desktop runtime binary: ${path}`);
      }
      const sha256 = createHash("sha256").update(bytes).digest("hex");
      // LFS has its own crate version, and the pre-cutover Windows launcher
      // still has no supported stable-installation commands (including version).
      // Their exact bytes are checked without claiming those commands work.
      if (versioned.includes(name) && !(windows && name === "svode-launcher")) {
        const output = execFileSync(path, ["--version"], {
          encoding: "utf8",
          timeout: 30000,
        }).trim();
        const reported = output.split(/\s+/).pop();
        if (reported !== version) {
          throw new Error(
            `${path} reports ${reported}, the desktop product version is ${version}`,
          );
        }
      }
      return `${sha256}  ${filename}`;
    })
    .join("\n");
}

const [command, dir, argument, ...rest] = process.argv.slice(2);
if (
  rest.length ||
  !dir ||
  (command !== "record" && (command !== "check" || !argument))
) {
  throw new Error(
    "usage: desktop-runtime-bundle.mjs record <bin dir> [target triple] | check <bin dir> <checksums>",
  );
}
if (command === "record") {
  console.log(record(resolve(dir), argument));
} else {
  const expected = readFileSync(argument, "utf8")
    .replaceAll("\r\n", "\n")
    .trimEnd();
  const actual = record(resolve(dir));
  if (expected !== actual) {
    throw new Error(
      `Desktop runtime binary checksums differ:\nexpected:\n${expected}\nactual:\n${actual}`,
    );
  }
  console.log(
    `Desktop runtime ${productVersion()} matches the recorded binary bytes:\n${actual}`,
  );
}
