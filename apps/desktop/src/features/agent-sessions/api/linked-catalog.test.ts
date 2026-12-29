import { expect, test } from "bun:test";
import { mergeLinkedCatalog, unconfirmedLinkedRows, type LinkedCatalogGroup } from "./linked-catalog";
import { listedSession, listResult } from "../model/testing/catalog";
import {
  agentSessionNavigationKey,
  confirmedMissingAgentSessionKeys,
  agentSessionForNavigationKey,
} from "../model/navigation";
import { agentSessionTargetFor, resolveAgentSessionId } from "../model/target";
import { isActiveAgentSession } from "../model/active";
import { attachmentSendParts } from "../chat/hooks/chat-attachment-send";
import type { AgentSessionSourceReport } from "@/platform/agent-sessions/agent-sessions-api";
const a = { machineId: "a", projectId: "same" },
  b = { machineId: "b", projectId: "same" };
const aKey = `svode-remote:${JSON.stringify([a.machineId, a.projectId])}`;
const bOwner = { machineId: b.machineId, participantId: "owner-b" };
const group: LinkedCatalogGroup = {
  groupId: "linked",
  origin: a,
  admissions: [
    { address: a, token: "a-link" },
    { address: b, token: "b-link" },
  ],
  choices: [
    { address: a, key: aKey, machineName: "A" },
    { address: b, key: "same", machineName: "B" },
  ],
};
const report: AgentSessionSourceReport = {
  source: "codex",
  status: "ok",
  counts: {
    recordsRead: 1,
    candidates: 1,
    returnedSessions: 1,
    unresolvedCandidates: 0,
    incompleteCandidates: 0,
  },
  diagnostics: [],
};
const aRow = listedSession({
  id: `svode-remote:${JSON.stringify(["a", "same", "catalog-session:owner-a", "codex:same"])}`,
  projectPath: aKey,
  owner: { machineId: "a", participantId: "owner-a" },
});
const bRow = listedSession({
  id: "codex:same",
  projectPath: "/b",
  owner: bOwner,
  launchId: "launch",
  aliasIds: ["codex:alias"],
  status: { state: "working", source: "runtime", confidence: "exact" } as never,
  runtime: {
    live: true,
    ptyId: "b-terminal",
    acpSession: { agent: "codex", namespace: "native", sessionId: "same" },
  },
});
const own = {
  ...listResult([aRow]),
  projectPath: aKey,
  owner: aRow.owner,
  sources: [report],
};
const other = {
  ...listResult([bRow]),
  projectPath: "/b",
  owner: bOwner,
  sources: [report],
};

test("linked merge retains same-native identity, source lease and per-source absence proofs", async () => {
  const merged = await mergeLinkedCatalog(
    own,
    group,
    false,
    false,
    () => true,
    async (association) => {
      expect(association.targetAdmission).toBe("b-link");
      return {
        available: true,
        lease: "b-lease",
        projectPath: "/b",
        list: other,
        capabilities: ["agent_sessions"],
        hostNativeOpen: true,
      };
    },
  );
  const foreign = merged.sessions[1]!;
  expect(merged.sessions.map((row) => row.id)).toEqual([aRow.id, bRow.id]);
  expect(foreign.runtime?.acpSession?.lease).toBe("b-lease");
  expect(foreign.linked?.hostNativeOpen).toBe(true);
  const key = agentSessionNavigationKey(foreign);
  expect(key).toMatchObject({
    kind: "session",
    sessionId: `svode-remote:${JSON.stringify(["b", "same", "catalog-session:owner-b", "codex:same"])}`,
  });
  expect(agentSessionForNavigationKey(key, merged.sessions)?.owner).toEqual(
    bOwner,
  );
  expect(
    resolveAgentSessionId(agentSessionTargetFor(foreign), merged.sessions, {}),
  ).toBe(bRow.id);
  expect(
    confirmedMissingAgentSessionKeys(merged.sourceLists![0]!, [key]),
  ).toEqual([]);
  const absent = await mergeLinkedCatalog(
    own,
    group,
    false,
    true,
    () => true,
    async () => ({
      available: true,
      lease: "b-lease",
      projectPath: "/b",
      list: { ...other, sessions: [] },
      confirmedSources: ["codex"],
      snapshot: other,
    }),
  );
  expect(absent.sessions).toHaveLength(1);
  expect(
    confirmedMissingAgentSessionKeys(absent.sourceLists![1]!, [key]),
  ).toEqual([key]);
});

test("offline B restores metadata without leases or false removal, incomplete empty list retains stale rows", async () => {
  const snapshot = {
    ...other,
    sessions: [{ ...bRow, sourceHadTerminal: true, runtime: { live: true } }],
  };
  for (const response of [
    { available: false, snapshot },
    {
      available: true,
      lease: "b",
      projectPath: "/b",
      list: { ...other, status: "partial" as const, sessions: [] },
      snapshot,
    },
  ]) {
    const merged = await mergeLinkedCatalog(
      own,
      group,
      false,
      false,
      () => true,
      async () => response,
    );
    const foreign = merged.sessions[1]!;
    expect(foreign.sourceUnavailable).toBe(true);
    expect(foreign.linked?.lease).toBeUndefined();
    expect(foreign.linked?.hostNativeOpen).toBe(false);
    expect(isActiveAgentSession(foreign)).toBe(true);
    const key = agentSessionNavigationKey(foreign);
    expect(
      merged.sourceLists?.flatMap((result) =>
        confirmedMissingAgentSessionKeys(result, [key]),
      ),
    ).toEqual([]);
  }
});

test("device attachments can choose another source but host references cannot retarget", () => {
  expect(
    attachmentSendParts(
      [
        {
          type: "attachment",
          attachment: { path: "/tmp/file.png", name: "file", source: "device" },
        },
      ],
      aKey,
    ),
  ).toEqual([{ type: "device", path: "/tmp/file.png", name: "file" }]);
  expect(() =>
    attachmentSendParts(
      [
        {
          type: "attachment",
          attachment: {
            path: "/b/notes/",
            name: "notes",
            source: "host",
            sourceProject: "/b",
          },
        },
      ],
      aKey,
    ),
  ).toThrow();
  expect(
    attachmentSendParts(
      [
        {
          type: "attachment",
          attachment: { path: "/b/folder/", name: "folder", source: "device" },
        },
      ],
      "/b",
    ),
  ).toBeNull();
  expect(() =>
    attachmentSendParts(
      [
        {
          type: "attachment",
          attachment: { path: "/b/folder/", name: "folder", source: "device" },
        },
      ],
      aKey,
    ),
  ).toThrow();
});


test("passive and automatic force reads never activate an unopened linked local copy", async () => {
  const requests: Array<[boolean, boolean, boolean | undefined]> = [];
  const read = async (_: unknown, passive: boolean, force: boolean, activate?: boolean) => {
    requests.push([passive,force,activate]);
    return { available:false, snapshot:other };
  };
  const polled = await mergeLinkedCatalog(own,group,false,true,()=>true,read);
  expect(polled.sessions[1]?.sourceUnavailable).toBe(true);
  expect(polled.linkedSources?.[0]?.lease).toBeUndefined();
  await mergeLinkedCatalog(own,group,true,true,()=>true,read,undefined,true);
  await mergeLinkedCatalog(own,group,false,true,()=>true,read,undefined,true);
  expect(requests).toEqual([[false,true,false],[true,true,false],[false,true,true]]);
});

test("Home keeps a previous role's unverified linked row without restoring its lease or crossing an admission", async () => {
  const saved = await mergeLinkedCatalog(
    own,
    group,
    true,
    false,
    () => true,
    async () => ({ available: true, list: other, lease: "old" }),
  );
  const first = await mergeLinkedCatalog(
    own,
    group,
    false,
    false,
    () => true,
    async () => ({ available: false }),
  );
  const restored = unconfirmedLinkedRows(first, saved.sessions);
  expect(restored.map((row) => row.id)).toEqual([bRow.id]);
  expect(restored[0]!.sourceUnavailable).toBe(true);
  expect(restored[0]!.linked?.lease).toBeUndefined();
  for (const evidence of [
    { error: "addressDenied" as const },
    { confirmedSources: [report.source] },
  ]) {
    const result = await mergeLinkedCatalog(
      own,
      group,
      false,
      false,
      () => true,
      async () => ({ available: false, ...evidence }),
    );
    expect(unconfirmedLinkedRows(result, saved.sessions)).toEqual([]);
  }
  const changed = await mergeLinkedCatalog(
    own,
    { ...group, admissions: [] },
    false,
    false,
    () => true,
    async () => ({ available: false }),
  );
  expect(unconfirmedLinkedRows(changed, saved.sessions)).toEqual([]);
});
