// Record final native package bytes. This artifact is distributed beside the
// official release (not embedded in, or trusted from, the installed tree).
// Never execute a packaged binary or install a package to construct it.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  closeSync,
  constants,
  fstatSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  realpathSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const targets = ["macos-universal", "linux-amd64"];
const binaries = [
  "svode-desktop",
  "svode",
  "svode-mcp",
  "svode-launcher",
  "svode-lfs",
  "svode-server",
  "svode-speech",
];
const payloadFiles = [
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

function validateBuild(target, version, commit) {
  if (
    !targets.includes(target) ||
    !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version) ||
    !/^[0-9a-f]{40}$/.test(commit)
  ) {
    throw new Error(
      "Expected supported native target, exact version and build commit",
    );
  }
}

export function packageName(target, version) {
  return target === "macos-universal"
    ? `Svode_${version}_universal.dmg`
    : `Svode_${version}_amd64.deb`;
}

export function catalogName(target, version) {
  return `svode-${version}-${target}-installed-catalog-v1.json`;
}

function sameIdentity(a, b) {
  return (
    a.dev === b.dev &&
    a.ino === b.ino &&
    a.mode === b.mode &&
    a.size === b.size &&
    a.nlink === b.nlink &&
    a.mtimeNs === b.mtimeNs &&
    a.ctimeNs === b.ctimeNs
  );
}

function requireOrdinaryFile(meta, path) {
  if (!meta.isFile() || meta.nlink !== 1n) {
    throw new Error(`Expected a single-link regular file: ${path}`);
  }
}

function hashFile(path, expected) {
  requireOrdinaryFile(expected, path);
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const before = fstatSync(fd, { bigint: true });
    if (!sameIdentity(expected, before)) {
      throw new Error(`File changed while opening: ${path}`);
    }
    const hash = createHash("sha256");
    const buffer = Buffer.alloc(128 * 1024);
    let read;
    while ((read = readSync(fd, buffer, 0, buffer.length, null)) > 0) {
      hash.update(buffer.subarray(0, read));
    }
    if (
      !sameIdentity(before, fstatSync(fd, { bigint: true })) ||
      !sameIdentity(before, lstatSync(path, { bigint: true }))
    ) {
      throw new Error(`File changed while recording: ${path}`);
    }
    const size = Number(before.size);
    if (!Number.isSafeInteger(size)) throw new Error(`File too large: ${path}`);
    return { size, sha256: hash.digest("hex") };
  } finally {
    closeSync(fd);
  }
}

function portableComponent(name) {
  // All output is relative POSIX paths. Reject traversal, invalid Unicode,
  // ambiguous slash/backslash and control characters rather than normalize.
  if (
    name === "." ||
    name === ".." ||
    !name ||
    name.normalize("NFC") !== name ||
    /[\\/:\u0000-\u001f\u007f\uFFFD]/u.test(name)
  ) {
    throw new Error(
      `Unrecognized package path segment: ${JSON.stringify(name)}`,
    );
  }
}

function readTree(root) {
  const entries = [];
  function walk(path, relative) {
    const before = lstatSync(path, { bigint: true });
    const mode = (before.mode & 0o7777n).toString(8).padStart(4, "0");
    if ((before.mode & 0o7000n) !== 0n) {
      throw new Error(`Special mode in native package: ${relative}`);
    }
    if (before.isDirectory()) {
      if (relative) entries.push({ path: relative, kind: "dir", mode });
      for (const name of readdirSync(path).sort()) {
        portableComponent(name);
        walk(join(path, name), relative ? `${relative}/${name}` : name);
      }
      if (!sameIdentity(before, lstatSync(path, { bigint: true }))) {
        throw new Error(`Directory changed while recording: ${relative}`);
      }
    } else if (relative && before.isFile()) {
      entries.push({
        path: relative,
        kind: "file",
        mode,
        ...hashFile(path, before),
      });
    } else {
      throw new Error(`Unrecognized native package entry: ${relative}`);
    }
  }
  walk(root, "");
  entries.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  return entries;
}

function requireComplete(target, entries) {
  const mac = target === "macos-universal";
  const bin = mac ? "Contents/MacOS" : "usr/bin";
  const payload = mac
    ? "Contents/Resources/plugins/svode"
    : "usr/lib/Svode/plugins/svode";
  const required = [
    ...binaries.map((name) => `${bin}/${name}`),
    ...payloadFiles.map((name) => `${payload}/${name}`),
    ...(mac
      ? [
          "Contents/Info.plist",
          "Contents/Resources/icon.icns",
          "Contents/_CodeSignature/CodeResources",
        ]
      : [
          "usr/share/applications/Svode.desktop",
          "usr/lib/Svode/speech/libggml.so.0",
          "usr/lib/Svode/speech/libtranscribe.so.0.3",
        ]),
  ];
  const byPath = new Map(entries.map((entry) => [entry.path, entry]));
  for (const path of required) {
    const entry = byPath.get(path);
    if (entry?.kind !== "file" || entry.size === 0) {
      throw new Error(`Incomplete final package: ${path}`);
    }
  }
  for (const name of binaries) {
    if ((parseInt(byPath.get(`${bin}/${name}`).mode, 8) & 0o111) === 0) {
      throw new Error(`Non-executable packed binary: ${name}`);
    }
  }
}

// The actual CLI obtains this tree from the final native archive. Keeping
// the tree seam separate lets tests prove refusal and deterministic encoding
// without manufacturing or trusting a partial production manifest.
export function recordExtractedPackage(target, version, commit, archive, root) {
  validateBuild(target, version, commit);
  if (
    archive.name !== packageName(target, version) ||
    !Number.isSafeInteger(archive.size) ||
    archive.size <= 0 ||
    !/^[0-9a-f]{64}$/.test(archive.sha256)
  ) {
    throw new Error("Invalid exact package identity");
  }
  const metadata = lstatSync(root);
  if (!metadata.isDirectory() || metadata.isSymbolicLink()) {
    throw new Error("Expected actual package directory");
  }
  const entries = readTree(realpathSync(root));
  requireComplete(target, entries);
  return {
    schema: 1,
    version,
    target,
    buildCommit: commit,
    artifact: {
      name: archive.name,
      size: archive.size,
      sha256: archive.sha256,
    },
    entries,
  };
}

function nativeTool(command, args) {
  return execFileSync(command, args, {
    encoding: "utf8",
    timeout: 180_000,
    maxBuffer: 2 * 1024 * 1024,
  }).trim();
}

export function captureReleaseCatalog(target, version, commit, artifact) {
  validateBuild(target, version, commit);
  if (
    (target === "macos-universal" && process.platform !== "darwin") ||
    (target === "linux-amd64" &&
      (process.platform !== "linux" || process.arch !== "x64"))
  ) {
    throw new Error("Catalog requires the supported native packaging platform");
  }
  const path = resolve(artifact);
  const name = basename(path);
  if (name !== packageName(target, version)) {
    throw new Error("Unexpected release package filename");
  }
  const before = lstatSync(path, { bigint: true });
  const archive = { name, ...hashFile(path, before) };
  const scratch = mkdtempSync(join(tmpdir(), "svode-release-catalog-"));
  const extracted = join(scratch, "package");
  mkdirSync(extracted);
  let mounted = false;
  let result;
  try {
    let root = extracted;
    if (target === "macos-universal") {
      nativeTool("/usr/bin/hdiutil", [
        "attach",
        "-readonly",
        "-nobrowse",
        "-noautoopen",
        "-mountpoint",
        extracted,
        path,
      ]);
      mounted = true;
      root = join(extracted, "Svode.app");
      nativeTool("/usr/bin/codesign", ["--verify", "--deep", "--strict", root]);
      const plist = join(root, "Contents/Info.plist");
      for (const [key, value] of [
        ["CFBundleIdentifier", "app.svode.desktop"],
        ["CFBundleShortVersionString", version],
        ["CFBundleExecutable", "svode-desktop"],
      ]) {
        if (
          nativeTool("/usr/bin/plutil", [
            "-extract",
            key,
            "raw",
            "-o",
            "-",
            plist,
          ]) !== value
        ) {
          throw new Error(`Unexpected signed bundle ${key}`);
        }
      }
      const archs = nativeTool("/usr/bin/lipo", [
        "-archs",
        join(root, "Contents/MacOS/svode-desktop"),
      ])
        .split(/\s+/)
        .sort();
      if (archs.join(" ") !== "arm64 x86_64") {
        throw new Error("Expected universal Desktop executable");
      }
    } else {
      for (const [field, expected] of [
        ["Package", "svode"],
        ["Version", version],
        ["Architecture", "amd64"],
      ]) {
        if (nativeTool("/usr/bin/dpkg-deb", ["-f", path, field]) !== expected) {
          throw new Error(`Unexpected DEB ${field}`);
        }
      }
      nativeTool("/usr/bin/dpkg-deb", ["-x", path, extracted]);
    }
    result = recordExtractedPackage(target, version, commit, archive, root);
  } finally {
    // Detach only the mount we created. A failed detach must not cause
    // recursive deletion of a still-mounted tree.
    if (mounted) nativeTool("/usr/bin/hdiutil", ["detach", extracted]);
    rmSync(scratch, { recursive: true, force: true });
  }
  const after = lstatSync(path, { bigint: true });
  // Native read-only hdiutil attach changes DMG ctime (metadata) even
  // when all bytes and the physical file remain unchanged. Require exact
  // device/inode/mode/nlink/mtime/size, and hash the entire archive again
  // from a stable descriptor after detach. Never substitute ctime or
  // nominal version for proof of actual content.
  const physicalBefore =
    target === "macos-universal"
      ? { ...before, ctimeNs: after.ctimeNs }
      : before;
  if (!sameIdentity(physicalBefore, after)) {
    throw new Error("Release artifact physical identity changed");
  }
  const reread = hashFile(path, after);
  if (reread.size !== archive.size || reread.sha256 !== archive.sha256) {
    throw new Error(
      "Release artifact content changed after catalog observation",
    );
  }
  return result;
}

export function encodeCatalog(catalog) {
  return JSON.stringify(catalog, null, 2) + "\n";
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  const [command, target, version, commit, artifact, expected, ...rest] =
    process.argv.slice(2);
  if (
    rest.length ||
    !artifact ||
    !(command === "record" ? !expected : command === "check" && expected)
  ) {
    throw new Error(
      "usage: desktop-release-catalog.mjs record <target> <version> <commit> <artifact> | check <target> <version> <commit> <artifact> <catalog>",
    );
  }
  const actual = encodeCatalog(
    captureReleaseCatalog(target, version, commit, artifact),
  );
  if (command === "record") process.stdout.write(actual);
  else if (readFileSync(expected, "utf8") !== actual) {
    throw new Error("Final package catalog does not match exact artifact");
  }
}
