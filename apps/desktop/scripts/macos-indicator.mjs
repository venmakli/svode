// Keep the Finder action inside the app. Replacement and uninstall then
// remove the old helper with the same bundle, without a login item or alias.
import { execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, URL } from "node:url";

export function buildServerCheck(app, identifier, version, executable) {
  const name = "Check Svode Server";
  const helper = join(app, "Contents", "Helpers", name + ".app");
  const contents = join(helper, "Contents");
  const binary = join(contents, "MacOS", "svode-check");
  mkdirSync(join(contents, "MacOS"), { recursive: true });
  const archs = execFileSync("lipo", ["-archs", executable], {
    encoding: "utf8",
  })
    .trim()
    .split(/\s+/);
  execFileSync("xcrun", [
    "clang",
    ...archs.flatMap((arch) => ["-arch", arch]),
    "-mmacosx-version-min=11.0",
    "-fobjc-arc",
    "-framework",
    "Foundation",
    fileURLToPath(new URL("./check-server.m", import.meta.url)),
    "-o",
    binary,
  ]);
  const plist = join(contents, "Info.plist");
  const info = {
    CFBundleExecutable: "svode-check",
    CFBundleIdentifier: identifier,
    CFBundleVersion: version,
    CFBundleShortVersionString: version,
    CFBundlePackageType: "APPL",
    CFBundleName: name,
    CFBundleDisplayName: name,
    CFBundleDevelopmentRegion: "en",
    LSUIElement: true,
  };
  writeFileSync(plist, JSON.stringify(info));
  execFileSync("plutil", ["-convert", "xml1", plist]);
  for (const [locale, title] of [
    ["en", name],
    ["ru", "Проверить сервер Svode"],
  ]) {
    const dir = join(contents, "Resources", locale + ".lproj");
    mkdirSync(dir, { recursive: true });
    writeFileSync(
      join(dir, "InfoPlist.strings"),
      `"CFBundleDisplayName" = "${title}";\n`,
    );
  }
  return helper;
}
