import { expect, test } from "bun:test";
import type {
  NavigationKey,
  NavigationResolvedItem,
} from "@/features/navigation";
import type { AgentSessionSourceReport, AgentSessionsListResult } from "../api";
import { createAgentSessionCatalogStore } from "./catalog-store";
import {
  followCatalogNavigation,
  missingSessionKeys,
} from "./catalog-navigation";
import { fakeCatalogApi, listedSession, listResult } from "./testing/catalog";

const key: NavigationKey = { kind: "session", sessionId: "codex:old" };
const item = { key, title: "Chat" };

function report(second: number): AgentSessionSourceReport {
  return {
    source: "codex",
    status: "ok",
    readAt: new Date(second * 1000).toISOString(),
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

function list(
  second: number,
  changes: Partial<AgentSessionsListResult> = {},
): AgentSessionsListResult {
  return {
    ...listResult([]),
    owner: { machineId: "local", participantId: "me" },
    terminalInstanceId: "owner",
    sources: [report(second)],
    ...changes,
  };
}

function fixture(
  items: NavigationResolvedItem[] = [item],
  kept: NavigationResolvedItem[] = [],
) {
  const calls: NavigationKey[][] = [];
  const titles: string[] = [];
  const api = fakeCatalogApi();
  let tick = 0;
  const catalog = createAgentSessionCatalogStore(api, () => ++tick);
  catalog.getState().setProject("/project");
  const subscription = followCatalogNavigation(catalog, () => ({
    projectPath: "/project",
    pinned: items,
    kept,
    forget: async (keys) => {
      calls.push(keys);
    },
    retitle: async (item) => {
      titles.push(item.title);
    },
  }));
  async function load(result: AgentSessionsListResult | Error) {
    api.list = async () => {
      if (result instanceof Error) throw result;
      return result;
    };
    await catalog.getState().load();
    return catalog.getState().listedAt;
  }
  return { calls, titles, catalog, load, subscription };
}

test("two window completions of one Codex read keep a returning key and its canonical alias", async () => {
  for (const id of ["codex:old", "codex:canonical"]) {
    const { load, calls, titles, subscription } = fixture();
    const first = await load(list(1));
    expect(
      await load(
        list(1, {
          sources: [report(1), { ...report(3), source: "claude-code" }],
        }),
      ),
    ).not.toEqual(first);
    await load(
      list(2, {
        sessions: [
          listedSession({ id, aliasIds: ["codex:old"], title: "Found" }),
        ],
      }),
    );
    expect(titles).toEqual(["Found"]);
    await load(list(3));
    expect(calls).toEqual([]);
    await load(list(4));
    await load(list(5));
    expect(calls).toEqual([[key]]);
    subscription.stop();
  }
});

test("incomplete reads, errors and ownership changes start a new chain", async () => {
  for (const gap of [
    list(2, { sources: [] }),
    list(2, { sources: [report(2), report(3)] }),
    list(2, { sources: [{ ...report(2), readAt: undefined }] }),
    list(2, { sources: [{ ...report(2), readAt: "invalid" }] }),
    list(2, { sources: [{ ...report(2), status: "stale" }] }),
    list(2, { cache: { mode: "stale-snapshot" } }),
    list(2, { status: "partial" }),
    list(2, { terminalInstanceId: "other" }),
    list(2, { owner: { machineId: "local", participantId: "other" } }),
    list(2, { owner: undefined }),
    list(2, { projectPath: "/other" }),
    new Error("unavailable"),
    ...["acp-list-truncated", "acp-list-skipped"].map((code) =>
      list(2, {
        sources: [
          {
            ...report(2),
            diagnostics: [{ code, severity: "info", message: code }],
          },
        ],
      }),
    ),
  ]) {
    const { load, calls, subscription } = fixture();
    await load(list(1));
    await load(gap);
    await load(list(3));
    expect(calls).toEqual([]);
    await load(list(4));
    expect(calls).toEqual([[key]]);
    subscription.stop();
  }
});

test("a delayed older read cannot make another delivery of the newer one decisive", () => {
  const first = missingSessionKeys(list(2), [item], new Map());
  const late = missingSessionKeys(list(1), [item], first.codex);
  expect(late.gone).toEqual([]);
  expect(missingSessionKeys(list(2), [item], late.codex).gone).toEqual([]);
  expect(missingSessionKeys(list(3), [item], late.codex).gone).toEqual([key]);
});

test("a channel refresh breaks the chain even with a pending list", async () => {
  for (const inFlight of [true, false]) {
    const { load, calls, subscription } = fixture();
    await load(list(1));
    const pending = inFlight ? load(list(2)) : undefined;
    subscription.reconnected();
    await pending;
    await load(list(3));
    expect(calls).toEqual([]);
    await load(list(4));
    expect(calls).toEqual([[key]]);
    subscription.stop();
  }
});

test("only the exact linked copy can confirm its key during one admission", async () => {
  const foreign = {
    kind: "session",
    sessionId: 'svode-remote:["b","p","catalog-session:them","codex:old"]',
  } as const;
  const { load, calls, subscription } = fixture([
    item,
    { ...item, key: foreign },
  ]);
  const merged = (time: number, generation: number) =>
    list(1, {
      sourceLists: [
        list(1),
        list(time, {
          owner: { machineId: "b", participantId: "them" },
          projectPath: "/b",
          linkedSources: [
            {
              address: { machineId: "b", projectId: "p" },
              machineName: "B",
              available: true,
              generation,
            },
          ],
        }),
      ],
    });
  await load(merged(1, 1));
  await load(merged(2, 2));
  await load(merged(2, 2));
  expect(calls).toEqual([]);
  await load(merged(3, 2));
  expect(calls).toEqual([[foreign]]);
  subscription.stop();
});

test("launch, routine and other source keys retain their two-list rule", async () => {
  const launch = { kind: "sessionLaunch", launchId: "x" } as const;
  const other = { kind: "session", sessionId: "claude-code:a" } as const;
  const { load, calls, subscription } = fixture([
    { ...item, key: launch },
    {
      ...item,
      routine: { ownerKind: "project", ownerPath: "/project", routineId: "r" },
    },
    { ...item, key: other },
  ]);
  const result = list(1, {
    sources: [report(1), { ...report(1), source: "claude-code" }],
  });
  await load(result);
  await load(result);
  expect(calls).toEqual([[launch, key, other]]);
  subscription.stop();
});

test("manual unpin and close do not leave a confirmation on a newly kept key", async () => {
  const pinned = [item];
  const kept: NavigationResolvedItem[] = [];
  const { load, calls, subscription } = fixture(pinned, kept);
  await load(list(1));
  pinned.pop();
  await load(list(2));
  kept.push(item);
  await load(list(3));
  kept.pop();
  await load(list(4));
  kept.push(item);
  await load(list(5));
  expect(calls).toEqual([]);
  await load(list(6));
  expect(calls).toEqual([[key]]);
  subscription.stop();
});
