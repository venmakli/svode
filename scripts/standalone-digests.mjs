// Assemble the trust data shipped in Desktop from the native jobs of this
// release. Only the build-time records are inputs to the client bundle.
import { readFileSync } from "node:fs";
import { join } from "node:path";

const [directory, version] = process.argv.slice(2);
if (!directory || !version) {
  throw new Error(
    "usage: node scripts/standalone-digests.mjs <records dir> <version>",
  );
}

const targets = [
  "aarch64-apple-darwin",
  "x86_64-apple-darwin",
  "x86_64-unknown-linux-gnu",
];
const records = targets.map((target) => {
  const file = join(directory, `svode-${version}-${target}.tar.gz.sha256.json`);
  const record = JSON.parse(readFileSync(file, "utf8"));
  if (
    record.version !== version ||
    record.target !== target ||
    typeof record.sha256 !== "string" ||
    !/^[a-f0-9]{64}$/.test(record.sha256)
  ) {
    throw new Error(`Unexpected standalone digest record in ${file}`);
  }
  return { version, target, sha256: record.sha256 };
});

console.log(JSON.stringify(records, null, 2));
