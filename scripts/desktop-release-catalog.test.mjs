import { test } from "bun:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  linkSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
  captureReleaseCatalog,
  catalogName,
  encodeCatalog,
  packageName,
  recordExtractedPackage,
} from "./desktop-release-catalog.mjs";

const version = "0.0.12";
const commit = "1".repeat(40);
const names = [
  "svode-desktop",
  "svode",
  "svode-mcp",
  "svode-launcher",
  "svode-lfs",
  "svode-server",
  "svode-speech",
];
const payload = [
  ".claude-plugin/plugin.json",
  ".mcp.json",
  "bin/svode",
  "bin/svode-mcp",
  "mcp.json",
  "plugin.json",
  "skills/svode/SKILL.md",
  "skills/svode/references/model.md",
  "skills/svode/references/workflows.md",
];

function write(root, relative, value, mode = 0o644) {
  const file = join(root, relative);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, value);
  chmodSync(file, mode);
}

function fixture(root, target) {
  const mac = target === "macos-universal";
  const bin = mac ? "Contents/MacOS" : "usr/bin";
  const plugin = mac
    ? "Contents/Resources/plugins/svode"
    : "usr/lib/Svode/plugins/svode";
  for (const name of names)
    write(root, `${bin}/${name}`, `fixture:${name}`, 0o755);
  for (const name of payload)
    write(root, `${plugin}/${name}`, `payload:${name}`);
  for (const path of mac
    ? [
        "Contents/Info.plist",
        "Contents/Resources/icon.icns",
        "Contents/_CodeSignature/CodeResources",
      ]
    : [
        "usr/share/applications/Svode.desktop",
        "usr/lib/Svode/speech/libggml.so.0",
        "usr/lib/Svode/speech/libtranscribe.so.0.3",
      ]) {
    write(root, path, path);
  }
}

const native = process.platform === "win32" ? test.skip : test;

native(
  "full catalog is deterministic; changed main, companion and nested payload differ",
  () => {
    const dir = mkdtempSync(join(tmpdir(), "svode-release-catalog-unit-"));
    try {
      for (const target of ["macos-universal", "linux-amd64"]) {
        const root = join(dir, target);
        mkdirSync(root);
        fixture(root, target);
        const archive = {
          name: packageName(target, version),
          size: 1,
          sha256: "a".repeat(64),
        };
        const record = () =>
          recordExtractedPackage(target, version, commit, archive, root);
        const first = record();
        assert.equal(first.schema, 1);
        assert.equal(first.artifact.name, archive.name);
        assert.equal(first.target, target);
        assert.equal(first.buildCommit, commit);
        assert.equal(
          catalogName(target, version),
          `svode-${version}-${target}-installed-catalog-v1.json`,
        );
        assert.equal(encodeCatalog(first), encodeCatalog(record()));
        const paths = first.entries.map((part) => part.path);
        assert.deepEqual(paths, [...paths].sort());
        assert.equal(new Set(paths).size, paths.length);
        const mac = target === "macos-universal";
        for (const path of [
          mac ? "Contents/MacOS/svode-desktop" : "usr/bin/svode-desktop",
          mac ? "Contents/MacOS/svode-server" : "usr/bin/svode-server",
          mac
            ? "Contents/Resources/plugins/svode/skills/svode/SKILL.md"
            : "usr/lib/Svode/plugins/svode/skills/svode/SKILL.md",
        ]) {
          const prior = record();
          const original = prior.entries.find((entry) => entry.path === path);
          write(root, path, "exact altered bytes", parseInt(original.mode, 8));
          const changed = record();
          assert.notEqual(encodeCatalog(prior), encodeCatalog(changed));
          assert.notEqual(
            original.sha256,
            changed.entries.find((entry) => entry.path === path).sha256,
          );
        }
        write(root, "additional-resource", "a new resource");
        assert.ok(
          record().entries.some(
            (entry) => entry.path === "additional-resource",
          ),
        );
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  },
);

native(
  "unknown or incomplete exact artifact refuses instead of emitting a partial catalog",
  () => {
    const root = mkdtempSync(join(tmpdir(), "svode-release-catalog-refusal-"));
    try {
      const target = "linux-amd64";
      fixture(root, target);
      const archive = {
        name: packageName(target, version),
        size: 2,
        sha256: "b".repeat(64),
      };
      const record = () =>
        recordExtractedPackage(target, version, commit, archive, root);
      assert.throws(() =>
        recordExtractedPackage("windows", version, commit, archive, root),
      );
      assert.throws(() =>
        recordExtractedPackage(target, version, "wrong", archive, root),
      );
      assert.throws(() =>
        recordExtractedPackage(
          target,
          version,
          commit,
          { ...archive, name: "wrong.deb" },
          root,
        ),
      );
      assert.throws(() =>
        recordExtractedPackage(
          target,
          version,
          commit,
          { ...archive, sha256: "short" },
          root,
        ),
      );
      const main = join(root, "usr/bin/svode-desktop");
      const extra = join(root, "extra");
      symlinkSync(main, extra);
      assert.throws(record, /Unrecognized native package entry/);
      rmSync(extra);
      linkSync(main, extra);
      assert.throws(record, /single-link regular file/);
      rmSync(extra);
      write(root, "bad:component", "bad");
      assert.throws(record, /Unrecognized package path/);
      rmSync(join(root, "bad:component"));
      chmodSync(main, 0o644);
      assert.throws(record, /Non-executable/);
      chmodSync(main, 0o755);
      rmSync(main);
      assert.throws(record, /Incomplete final package/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

// Native packaging proof can be requested explicitly after implementation.
// These fixtures never run any packed executable or install a package.
const macNative =
  process.platform === "darwin" &&
  process.env.SVODE_TEST_NATIVE_RELEASE_CATALOG === "1"
    ? test
    : test.skip;
macNative(
  "records exact final universal signed app from native read-only DMG",
  () => {
    const root = mkdtempSync(join(tmpdir(), "svode-release-catalog-native-"));
    try {
      const staging = join(root, "staging");
      const app = join(staging, "Svode.app");
      fixture(app, "macos-universal");
      // Use an actual universal Mach-O with native ad-hoc signatures, not
      // executable shell placeholders; nothing from the fixture is launched.
      const source = join(root, "main.c");
      writeFileSync(source, "int main(void) { return 0; }\n");
      const executable = join(root, "fixture");
      execFileSync("/usr/bin/clang", [
        "-arch",
        "arm64",
        "-arch",
        "x86_64",
        source,
        "-o",
        executable,
      ]);
      const macos = join(app, "Contents/MacOS");
      rmSync(join(app, "Contents/_CodeSignature"), { recursive: true });
      write(
        app,
        "Contents/Info.plist",
        `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>app.svode.desktop</string>
<key>CFBundleName</key><string>Svode</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>svode-desktop</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>${version}</string>
</dict></plist>`,
      );
      for (const name of names) {
        const path = join(macos, name);
        copyFileSync(executable, path);
        chmodSync(path, 0o755);
        if (name !== "svode-desktop")
          execFileSync("/usr/bin/codesign", [
            "--force",
            "--sign",
            "-",
            "--timestamp=none",
            path,
          ]);
      }
      execFileSync("/usr/bin/codesign", [
        "--force",
        "--sign",
        "-",
        "--timestamp=none",
        app,
      ]);
      const dmg = join(root, packageName("macos-universal", version));
      execFileSync("/usr/bin/hdiutil", [
        "create",
        "-srcfolder",
        staging,
        "-format",
        "UDZO",
        "-volname",
        "Svode QA Catalog",
        dmg,
      ]);
      const first = captureReleaseCatalog(
        "macos-universal",
        version,
        commit,
        dmg,
      );
      assert.ok(
        first.entries.some(
          (entry) => entry.path === "Contents/MacOS/svode-desktop",
        ),
      );
      assert.ok(
        first.entries.some(
          (entry) => entry.path === "Contents/_CodeSignature/CodeResources",
        ),
      );
      assert.equal(
        encodeCatalog(first),
        encodeCatalog(
          captureReleaseCatalog("macos-universal", version, commit, dmg),
        ),
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
  180_000,
);

const linuxNative =
  process.platform === "linux" &&
  process.arch === "x64" &&
  process.env.SVODE_TEST_NATIVE_RELEASE_CATALOG === "1"
    ? test
    : test.skip;
linuxNative(
  "records exact final amd64 fixture DEB without installation",
  () => {
    const root = mkdtempSync(join(tmpdir(), "svode-release-catalog-native-"));
    try {
      const packageRoot = join(root, "package");
      fixture(packageRoot, "linux-amd64");
      write(
        packageRoot,
        "DEBIAN/control",
        `Package: svode\nVersion: ${version}\nArchitecture: amd64\nMaintainer: QA <qa@example.invalid>\nDescription: disposable native catalog fixture\n`,
      );
      const deb = join(root, packageName("linux-amd64", version));
      execFileSync("/usr/bin/dpkg-deb", [
        "--root-owner-group",
        "--build",
        packageRoot,
        deb,
      ]);
      const first = captureReleaseCatalog("linux-amd64", version, commit, deb);
      assert.ok(
        first.entries.some((entry) => entry.path === "usr/bin/svode-desktop"),
      );
      assert.ok(
        first.entries.some(
          (entry) => entry.path === "usr/lib/Svode/speech/libggml.so.0",
        ),
      );
      assert.ok(
        !first.entries.some((entry) => entry.path.startsWith("DEBIAN")),
      );
      assert.equal(
        encodeCatalog(first),
        encodeCatalog(
          captureReleaseCatalog("linux-amd64", version, commit, deb),
        ),
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
  180_000,
);
