import { expect, test } from "bun:test";
import type { NavigationItem, NavigationKey } from "@/features/navigation";
import type { AgentSessionSourceReport, AgentSessionsListResult } from "../api";
import {
  agentSessionForNavigationKey,
  agentSessionNavigationIndex,
  agentSessionNavigationKey,
  confirmedMissingAgentSessionKeys,
  goneAgentSessionKeys,
  retitledAgentSessionItems,
} from "./navigation";
import { listResult, listedSession } from "./testing/catalog";

function report(
  source: AgentSessionSourceReport["source"],
  status: AgentSessionSourceReport["status"] = "ok",
): AgentSessionSourceReport {
  return {
    source,
    status,
    readAt: "2026-09-29T10:00:00Z",
    counts: {
      recordsRead: 0,
      candidates: 0,
      returnedSessions: 0,
      unresolvedCandidates: 0,
      incompleteCandidates: 0,
    },
    diagnostics: [],
  };
}

function fullList(
  overrides: Partial<AgentSessionsListResult> = {},
): AgentSessionsListResult {
  return {
    ...listResult([
      listedSession({ id: "codex:kept" }),
      listedSession({ id: "claude-code:canonical", launchId: "launch-1" }),
    ]),
    sources: [report("codex"), report("claude-code")],
    ...overrides,
  };
}

const keys: NavigationKey[] = [
  { kind: "session", sessionId: "codex:kept" },
  { kind: "session", sessionId: "codex:gone" },
  { kind: "session", sessionId: "claude-code:gone" },
  { kind: "sessionLaunch", launchId: "launch-1" },
  { kind: "sessionLaunch", launchId: "launch-gone" },
  { kind: "page", path: "notes" },
];

test("a complete fresh list confirms only absent session keys", () => {
  expect(confirmedMissingAgentSessionKeys(fullList(), keys)).toEqual([
    { kind: "session", sessionId: "codex:gone" },
    { kind: "session", sessionId: "claude-code:gone" },
    { kind: "sessionLaunch", launchId: "launch-gone" },
  ]);
});

test("a partial read or a list saved before the app started confirms nothing", () => {
  for (const result of [
    fullList({ status: "partial" }),
    fullList({ cache: { mode: "stale-snapshot" } }),
  ]) {
    expect(confirmedMissingAgentSessionKeys(result, keys)).toEqual([]);
  }
});

test("an agent with an unread one of its sources keeps its sessions", () => {
  const result = fullList({
    sources: [report("codex", "stale"), report("codex"), report("claude-code")],
  });

  expect(confirmedMissingAgentSessionKeys(result, keys)).toEqual([
    { kind: "session", sessionId: "claude-code:gone" },
  ]);
});

test("an unread source keeps its sessions and every launch key", () => {
  const result = fullList({
    sources: [report("codex"), report("claude-code", "stale")],
  });

  expect(confirmedMissingAgentSessionKeys(result, keys)).toEqual([
    { kind: "session", sessionId: "codex:gone" },
  ]);
});

test("a launch key pinned before keeps addressing the session of its launch", () => {
  const canonical = listedSession({
    id: "claude-code:canonical",
    launchId: "launch-1",
  });
  const pinned: NavigationItem[] = [
    {
      key: { kind: "sessionLaunch", launchId: "launch-1" },
      title: "Routine run",
    },
  ];

  expect(agentSessionNavigationKey(canonical)).toEqual({
    kind: "session",
    sessionId: "claude-code:canonical",
  });
  expect(agentSessionNavigationIndex(pinned, canonical)).toBe(0);
  expect(
    agentSessionNavigationIndex(pinned, listedSession({ id: "codex:other" })),
  ).toBe(-1);
});

test("a pinned key resolves to the catalog session, a launch key to the session of its launch", () => {
  const canonical = listedSession({
    id: "claude-code:canonical",
    launchId: "launch-1",
  });
  const launchKey: NavigationKey = {
    kind: "sessionLaunch",
    launchId: "launch-1",
  };

  expect(agentSessionForNavigationKey(launchKey, [canonical])).toBe(canonical);
  expect(
    agentSessionForNavigationKey({ kind: "session", sessionId: "codex:gone" }, [
      canonical,
    ]),
  ).toBeNull();
});

test("a listed session with a new title refreshes its pin snapshot under the stored key", () => {
  const session = listedSession({
    id: "codex:a",
    title: "Fix login",
    launchId: "launch-a",
  });
  const pinned: NavigationItem[] = [
    { key: { kind: "sessionLaunch", launchId: "launch-a" }, title: "codex:a" },
    { key: { kind: "session", sessionId: "codex:gone" }, title: "Gone" },
  ];

  expect(retitledAgentSessionItems(pinned, [session])).toEqual([
    {
      key: { kind: "sessionLaunch", launchId: "launch-a" },
      title: "Fix login",
    },
  ]);
  expect(
    retitledAgentSessionItems(
      [{ ...pinned[0], title: "Fix login" }],
      [session],
    ),
  ).toEqual([]);
});

test("a key saved with another link of a conversation addresses its record", () => {
  const chain = listedSession({ id: "hermes:root", aliasIds: ["hermes:tip"] });
  const tipKey: NavigationKey = { kind: "session", sessionId: "hermes:tip" };
  const result = {
    ...listResult([chain]),
    sources: [report("hermes")],
  };

  expect(agentSessionForNavigationKey(tipKey, [chain])).toBe(chain);
  expect(
    agentSessionNavigationIndex([{ key: tipKey, title: "Chat" }], chain),
  ).toBe(0);
  expect(confirmedMissingAgentSessionKeys(result, [tipKey])).toEqual([]);
});

test("a session is gone once two lists in a row confirm it missing (DF-210 R3)", () => {
  const launch: NavigationKey = { kind: "sessionLaunch", launchId: "l1" };
  const old: NavigationKey = { kind: "session", sessionId: "codex:old" };
  // A list read before Desktop kept the launch does not show it.
  const first = goneAgentSessionKeys(new Set(), [launch, old]);
  expect(first.gone).toEqual([]);
  // The next list shows the launch; the old session is still missing.
  const second = goneAgentSessionKeys(first.missing, [old]);
  expect(second.gone).toEqual([old]);
  expect(goneAgentSessionKeys(second.missing, []).gone).toEqual([]);
});

test("an equal canonical session on another machine or participant cannot satisfy or remove this copy's key", () => {
  const projectPath = 'svode-remote:["machine-a","same-project"]';
  const owner = { machineId: "machine-a", participantId: "owner-a" };
  const key = (machine: string, participant: string, id: string): NavigationKey => ({
    kind: "session",
    sessionId: "svode-remote:" + JSON.stringify([machine, "same-project", "catalog-session:" + participant, id]),
  });
  const same = key("machine-a", "owner-a", "codex:same");
  const anotherMachine = key("machine-b", "owner-a", "codex:same");
  const anotherParticipant = key("machine-a", "owner-b", "codex:same");
  if (same.kind !== "session") throw new Error("session key");
  const row = listedSession({ id: same.sessionId, projectPath, owner });
  expect(agentSessionForNavigationKey(same, [row])).toBe(row);
  expect(agentSessionForNavigationKey(anotherMachine, [row])).toBeNull();
  expect(agentSessionForNavigationKey(anotherParticipant, [row])).toBeNull();
  expect(confirmedMissingAgentSessionKeys(fullList({
    projectPath, owner, sessions: [],
  }), [same, anotherMachine, anotherParticipant])).toEqual([same]);
});
