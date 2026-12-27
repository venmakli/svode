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
  const { transfers, positions, pages, cases, recovery, lost } = JSON.parse(actual);
  assert.deepEqual(recovery, [["connected", false], ["connected", true], ["restarted", true], 3]);
  const { plan, restored, delivered, lag } = JSON.parse(actual).interests;
  const project = { machineId: cases[0].result.hello.machine.id, projectId: "A" };
  const space = { scope: "space", project, spaceId: "notes" };
  assert.deepEqual(plan, [
    { subscribe: [{ scope: "project", project }, "project_details", true] },
    { subscribe: [{ scope: "host" }, "device_agents", true] },
    { subscribe: [space, "pages", true] },
    { watch: [space, true] },
    { snapshot: { scope: "project", project } },
  ]);
  assert.deepEqual(restored, plan);
  assert.deepEqual(delivered.map(({ evidence }) => evidence), [
    { path: "Plan.md", writeNonce: "own" },
    { path: "Plan.md", writeNonce: null },
    { phase: "started" },
    { phase: "finished", relocations: [{ from: "Plan.md", to: "Moved.md" }] },
  ]);
  assert.deepEqual(lag, { kind: "refresh" });
  assert.deepEqual(lost.sent.map((call) => call.type), [
    "request", "operation_outcome", "operation_outcome", "operation_outcome",
  ]);
  assert.equal(lost.sent[0].key.instanceId, cases[0].result.hello.instanceId);
  for (const call of lost.sent) {
    assert.equal(call.operation, "create_page");
    assert.deepEqual(call.address, space);
    assert.deepEqual(call.key, lost.sent[0].key);
    if (call.type === "operation_outcome") assert.ok(!("params" in call));
  }
  assert.deepEqual(lost.results, [
    null, { status: "running" }, { status: "completed", value: { path: "Once.md" } },
  ]);
  assert.equal(lost.changed.class, "operation_outcome_unknown");
  assert.equal(pages.sent.length, 2);
  for (const { request } of pages.sent) {
    assert.equal(request.operation, "read_page");
    assert.deepEqual(request.address, {
      scope: "space",
      project: { machineId: cases[0].result.hello.machine.id, projectId: "A" },
      spaceId: "notes",
    });
    assert.deepEqual(request.params, { path: "Plan.md" });
  }
  assert.deepEqual(pages.results, [
    { Ok: { body: "text", source_version: "1" } },
    { Err: { class: "runtime_restarted" } },
  ]);
  assert.equal(pages.denied.class, "capability_unavailable");
  assert.equal(BigInt(positions.after), source + 5n);
  assert.deepEqual(positions.items.map((item) => item.kind), ["delta", "snapshot", "delta"]);
  assert.equal(BigInt(transfers.offset), source);
  assert.equal(BigInt(transfers.length), total);
  assert.deepEqual(transfers.bytes, [0, 254, 31, 255]);
}
console.log(`Native and WASM client transcripts match (${native.length} runs).`);
