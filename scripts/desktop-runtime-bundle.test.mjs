import { test } from "bun:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { buildServerCheck } from "../apps/desktop/scripts/macos-indicator.mjs";
import { productVersion } from "./plugin-payload.mjs";

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const desktop = join(root, "apps/desktop");
const script = join(root, "scripts/desktop-runtime-bundle.mjs");
const nativeScripts = process.platform === "win32" ? test.skip : test;

function run(path, args, env = process.env) {
  return spawnSync(process.execPath, [path, ...args], {
    encoding: "utf8",
    env,
  });
}

function executable(path, text) {
  writeFileSync(path, `#!/bin/sh\n${text}\n`);
  chmodSync(path, 0o755);
}

const macScripts = process.platform === "darwin" ? test : test.skip;

macScripts("Finder check starts only the bundled passive command", () => {
  const fixture = mkdtempSync(join(tmpdir(), "svode-finder-check-"));
  try {
    const app = join(fixture, "Svode.app");
    const bin = join(app, "Contents/MacOS");
    mkdirSync(bin, { recursive: true });
    executable(join(bin, "svode-server"), 'printf "%s\\n" "$@"');
    const helper = buildServerCheck(
      app,
      "app.svode.desktop.check-server",
      productVersion(),
      process.execPath,
    );
    const run = spawnSync(
      join(helper, "Contents/MacOS/svode-check"),
      ["ignored-argument"],
      { encoding: "utf8" },
    );
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout, "--check-server\n");
    const info = readFileSync(join(helper, "Contents/Info.plist"), "utf8");
    assert.match(info, /<key>LSUIElement<\/key>\s*<true\/>/);
    const ru = join(helper, "Contents/Resources/ru.lproj/InfoPlist.strings");
    assert.match(readFileSync(ru, "utf8"), /Проверить сервер Svode/);
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});

test("all Desktop configurations bundle the same canonical runtime sidecars", () => {
  const config = (name) =>
    JSON.parse(readFileSync(join(desktop, "src-tauri", name), "utf8"));
  const base = config("tauri.conf.json").bundle.externalBin;
  const windows = config("tauri.windows.conf.json").bundle.externalBin;
  const linux = config("tauri.linux.conf.json").bundle?.externalBin ?? base;
  assert.deepEqual(windows, base);
  assert.deepEqual(linux, base);
  assert.equal(
    base.filter((name) => name === "binaries/svode-server").length,
    1,
  );
  assert.equal(
    base.some((name) => name.includes("svode-remote-agent")),
    false,
  );
});

nativeScripts(
  "Windows build copies the real target artifact over its isolated check placeholder",
  () => {
    const fixture = mkdtempSync(join(tmpdir(), "svode-sidecar-build-"));
    try {
      const scripts = join(fixture, "apps/desktop/scripts");
      const tauri = join(fixture, "apps/desktop/src-tauri");
      const target = join(fixture, "target");
      const shim = join(fixture, "shim");
      for (const path of [
        scripts,
        tauri,
        target,
        shim,
        join(fixture, "crates/svode-server"),
      ]) {
        mkdirSync(path, { recursive: true });
      }
      for (const name of [
        "build-svode-server.mjs",
        "sidecar.mjs",
        "cargo-target.mjs",
        "prepare-sidecar-placeholders.mjs",
      ]) {
        copyFileSync(join(desktop, "scripts", name), join(scripts, name));
      }
      copyFileSync(
        join(desktop, "src-tauri/tauri.windows.conf.json"),
        join(tauri, "tauri.windows.conf.json"),
      );
      // Exercise the production build entrypoint and copy path without a cold
      // cross-toolchain build. Native executable proof belongs to installer CI.
      executable(
        join(shim, "cargo"),
        `
if [ "$1" = metadata ]; then
  printf '{"target_directory":"%s"}\n' "$FAKE_CARGO_TARGET"
  exit 0
fi
[ "$*" = 'build -p svode-server --profile release --bin svode-server --target x86_64-pc-windows-msvc' ] || exit 2
mkdir -p "$FAKE_CARGO_TARGET/x86_64-pc-windows-msvc/release"
printf 'fixture server artifact bytes' > "$FAKE_CARGO_TARGET/x86_64-pc-windows-msvc/release/svode-server.exe"
`,
      );
      const env = {
        ...process.env,
        PATH: `${shim}:${process.env.PATH}`,
        FAKE_CARGO_TARGET: target,
        CARGO_TARGET_DIR: target,
        TAURI_ENV_TARGET_TRIPLE: "x86_64-pc-windows-msvc",
      };
      const placeholder = run(
        join(scripts, "prepare-sidecar-placeholders.mjs"),
        [],
        env,
      );
      assert.equal(placeholder.status, 0, placeholder.stderr);
      const server = join(
        tauri,
        "binaries/svode-server-x86_64-pc-windows-msvc.exe",
      );
      assert.equal(readFileSync(server, "utf8"), "@echo off\r\nexit /b 1\r\n");
      const result = run(join(scripts, "build-svode-server.mjs"), [], env);
      assert.equal(result.status, 0, result.stderr);
      assert.equal(
        readFileSync(server, "utf8"),
        "fixture server artifact bytes",
      );
      assert.deepEqual(
        readFileSync(server),
        readFileSync(
          join(target, "x86_64-pc-windows-msvc/release/svode-server.exe"),
        ),
      );
      assert.equal(
        existsSync(
          join(tauri, "binaries/svode-remote-agent-x86_64-pc-windows-msvc.exe"),
        ),
        false,
      );
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  },
);

nativeScripts(
  "artifact diagnostics require matching versions and byte-identical runtime companions",
  () => {
    const fixture = mkdtempSync(join(tmpdir(), "svode-runtime-bundle-"));
    try {
      const staged = join(fixture, "staged");
      const installed = join(fixture, "installed");
      const checksums = join(fixture, "runtime-binaries.sha256");
      const triple =
        process.platform === "darwin"
          ? "aarch64-apple-darwin"
          : "x86_64-unknown-linux-gnu";
      mkdirSync(staged);
      mkdirSync(installed);
      const names = [
        "svode",
        "svode-mcp",
        "svode-server",
        "svode-launcher",
        "svode-lfs",
      ];
      for (const name of names) {
        executable(
          join(staged, `${name}-${triple}`),
          `echo ${name} ${productVersion()}`,
        );
        const dest = join(installed, name);
        copyFileSync(join(staged, `${name}-${triple}`), dest);
        chmodSync(dest, 0o755);
      }
      const record = () => run(script, ["record", staged, triple]);
      const check = () => run(script, ["check", installed, checksums]);
      const expected = record();
      assert.equal(expected.status, 0, expected.stderr);
      assert.deepEqual(
        expected.stdout
          .trim()
          .split("\n")
          .map((line) => line.split("  ")[1]),
        names,
      );
      writeFileSync(checksums, expected.stdout);
      assert.equal(check().status, 0);
      // An identical reported version from a different build is not enough.
      executable(
        join(installed, "svode-server"),
        `echo svode-server ${productVersion()}\n# another build`,
      );
      assert.match(check().stderr, /binary checksums differ/);
      copyFileSync(
        join(staged, `svode-server-${triple}`),
        join(installed, "svode-server"),
      );
      // Non-versioned companions still need to match the recorded bytes.
      writeFileSync(join(installed, "svode-lfs"), "different LFS bytes");
      assert.match(check().stderr, /binary checksums differ/);
      executable(join(staged, `svode-lfs-${triple}`), "exit 1");
      assert.match(record().stderr, /missing real Desktop runtime binary/);
      executable(join(staged, `svode-lfs-${triple}`), "echo lfs-fixture");
      executable(
        join(staged, `svode-server-${triple}`),
        "echo svode-server old-version",
      );
      assert.match(record().stderr, /reports old-version/);
      executable(join(staged, `svode-server-${triple}`), "exit 1");
      assert.notEqual(record().status, 0);
      unlinkSync(join(staged, `svode-server-${triple}`));
      assert.notEqual(record().status, 0);
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  },
);
