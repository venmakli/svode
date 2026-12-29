import {
  navigationKeyId,
  type NavigationStore,
  type NavigationKey,
  type NavigationResolvedItem,
} from "@/features/navigation";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { AgentSessionsListResult } from "../api";
import type { AgentSessionCatalogStore } from "./catalog-store";
import {
  confirmedMissingAgentSessionKeys,
  goneAgentSessionKeys,
  retitledAgentSessionItems,
  sessionIdInList,
} from "./navigation";
import { isCompleteSessionSource } from "./session-source";

interface CodexRead {
  scope: string;
  time: number;
  forgotten: boolean;
}

function codexRead(list: AgentSessionsListResult): CodexRead | null {
  const reports = list.sources.filter(({ source }) => source === "codex");
  const report = reports[0];
  const linked = list.linkedSources?.[0];
  if (
    !list.owner ||
    (linked && !linked.available) ||
    reports.length !== 1 ||
    !report?.readAt ||
    !isCompleteSessionSource(report)
  )
    return null;
  const time = Date.parse(report.readAt);
  if (!Number.isFinite(time)) return null;
  return {
    time: Math.floor(time / 1000),
    scope: JSON.stringify([
      list.projectPath,
      list.owner.machineId,
      list.owner.participantId,
      list.terminalInstanceId,
      linked?.instanceId,
      linked?.generation,
      linked?.originAdmission,
      linked?.targetAdmission,
    ]),
    forgotten: false,
  };
}

// A second delivery of one ACP list is not a second read. Keep each key's
// proof with its exact source, independently of other copies in a merged list.
export function missingSessionKeys(
  result: AgentSessionsListResult,
  items: NavigationResolvedItem[],
  previous: ReadonlyMap<string, CodexRead>,
) {
  const keys = items.map(({ key }) => key);
  const routines = new Set(
    items
      .filter((item) => item.routine)
      .map((item) => navigationKeyId(item.key)),
  );
  const other: NavigationKey[] = [];
  const codex = new Map<string, CodexRead>();
  const gone: NavigationKey[] = [];
  for (const list of result.sourceLists ?? [result]) {
    const read = codexRead(list);
    for (const key of confirmedMissingAgentSessionKeys(list, keys)) {
      const id = navigationKeyId(key);
      if (
        key.kind !== "session" ||
        routines.has(id) ||
        !sessionIdInList(list, key.sessionId)?.startsWith("codex:")
      ) {
        other.push(key);
        continue;
      }
      // An unqualified local key belongs only to the base list.
      if (
        !read ||
        (list.linkedSources?.length && !isRemoteCopyKey(key.sessionId))
      )
        continue;
      const before = previous.get(id);
      if (before?.scope === read.scope) {
        if (before.forgotten || read.time <= before.time) {
          codex.set(id, before);
          continue;
        }
        gone.push(key);
        codex.set(id, { ...read, forgotten: true });
      } else {
        codex.set(id, read);
      }
    }
  }
  return { codex, other, gone };
}

type Navigation = Pick<
  ReturnType<NavigationStore["getState"]>,
  "projectPath" | "pinned" | "kept" | "forget" | "retitle"
>;

export function followCatalogNavigation(
  catalog: AgentSessionCatalogStore,
  getNavigation: () => Navigation,
) {
  let missing: ReadonlySet<string> = new Set();
  let codex = new Map<string, CodexRead>();
  let interrupted = false;
  const stop = catalog.subscribe((state, previous) => {
    if (!state.result || state.projectPath !== previous.projectPath) {
      missing = new Set();
      codex.clear();
      interrupted = false;
      return;
    }
    if (
      state.error !== null ||
      state.targetAdmission !== previous.targetAdmission
    ) {
      codex.clear();
    }
    if (!state.loading && !state.refreshing) interrupted = false;
    if (state.listedAt === previous.listedAt) {
      // Separate full replies may land in the same millisecond. Never
      // carry a proof across a list whose contents we did not evaluate.
      if (state.result.sources !== previous.result?.sources) codex.clear();
      return;
    }
    const navigation = getNavigation();
    if (navigation.projectPath !== state.projectPath) {
      codex.clear();
      return;
    }
    const items = [...navigation.pinned, ...navigation.kept];
    const next = missingSessionKeys(state.result, items, codex);
    codex = interrupted ? new Map() : next.codex;
    const confirmed = goneAgentSessionKeys(missing, next.other);
    missing = confirmed.missing;
    const gone = [...confirmed.gone, ...next.gone];
    if (gone.length) void navigation.forget(gone);
    for (const item of retitledAgentSessionItems(
      items,
      state.result.sessions,
    )) {
      navigation.retitle(item).catch((error: unknown) => {
        console.error("Failed to update a session title:", error);
      });
    }
  });
  return {
    stop,
    reconnected() {
      codex.clear();
      const state = catalog.getState();
      interrupted = state.loading || state.refreshing;
    },
  };
}
