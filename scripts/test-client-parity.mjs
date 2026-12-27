// The native example writes one transcript per fragmentation pattern.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const native = readFileSync(0, "utf8").trim().split("\n");
assert.equal(native.length, 3);
const { instance } = await globalThis.WebAssembly.instantiate(readFileSync(process.argv[2]));
const { memory, replay } = instance.exports;
for (const expected of native) {
  const { fragment } = JSON.parse(expected);
  const source = 9_007_199_254_740_993n;
  const total = 9_007_199_254_740_999n;
  const buffer = replay(BigInt(fragment), source, total);
  const offset = Number(buffer & 0xffff_ffffn);
  const length = Number(buffer >> 32n);
  const bytes = new Uint8Array(memory.buffer, offset, length);
  const actual = new globalThis.TextDecoder().decode(bytes);
  assert.equal(actual, expected);
  const { transfers, positions } = JSON.parse(actual);
  assert.equal(BigInt(positions.after), source + 5n);
  assert.deepEqual(positions.items.map((item) => item.kind), ["delta", "snapshot", "delta"]);
  assert.equal(BigInt(transfers.offset), source);
  assert.equal(BigInt(transfers.length), total);
  assert.deepEqual(transfers.bytes, [0, 254, 31, 255]);
}
console.log(`Native and WASM client transcripts match (${native.length} runs).`);
