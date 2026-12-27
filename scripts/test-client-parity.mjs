// The native example writes one transcript per fragmentation pattern.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const native = readFileSync(0, "utf8").trim().split("\n");
assert.equal(native.length, 3);
const { instance } = await globalThis.WebAssembly.instantiate(readFileSync(process.argv[2]));
const { memory, replay } = instance.exports;
for (const expected of native) {
  const { fragment } = JSON.parse(expected);
  const buffer = replay(BigInt(fragment));
  const offset = Number(buffer & 0xffff_ffffn);
  const length = Number(buffer >> 32n);
  const bytes = new Uint8Array(memory.buffer, offset, length);
  assert.equal(new globalThis.TextDecoder().decode(bytes), expected);
}
console.log(`Native and WASM client transcripts match (${native.length} runs).`);
