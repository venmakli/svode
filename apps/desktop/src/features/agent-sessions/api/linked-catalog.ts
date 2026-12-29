import type { CopyChoice } from "@/features/project-copies";
import type { ProjectAddress } from "@/platform/project-copies/copies-api";
import {
  getLinkedSessionSource,
  type AgentSession,
  type AgentSessionsListResult,
  type LinkedSessionSourceRead,
  type LinkedSessionSourceView,
} from "@/platform/agent-sessions/agent-sessions-api";
import { releaseLinkedSession } from "@/platform/runtime/client";

export interface LinkedCatalogGroup {
  groupId: string;
  origin: ProjectAddress;
  choices: CopyChoice[];
  admissions?: { address: ProjectAddress; token: string }[];
}

export function sourceAddressKey(address: ProjectAddress) {
  return JSON.stringify([address.machineId, address.projectId]);
}

export function linkedCatalogSignature(
  group: LinkedCatalogGroup | undefined,
): string {
  return group
    ? JSON.stringify([
        group.groupId,
        sourceAddressKey(group.origin),
        group.choices
          .map((choice) => [
            sourceAddressKey(choice.address),
            group.admissions?.find(
              (a) =>
                sourceAddressKey(a.address) ===
                sourceAddressKey(choice.address),
            )?.token,
          ])
          .sort(),
      ])
    : "";
}

export async function readOwnLinkedSnapshot(
  group: LinkedCatalogGroup,
  projectPath: string,
): Promise<AgentSessionsListResult> {
  const token = group.admissions?.find(
    (entry) =>
      sourceAddressKey(entry.address) === sourceAddressKey(group.origin),
  )?.token;
  const read = await getLinkedSessionSource(
    {
      groupId: group.groupId,
      origin: group.origin,
      target: group.origin,
      originAdmission: token,
      targetAdmission: token,
    },
    true,
    false,
  ).catch(() => ({ available: false }) as LinkedSessionSourceRead);
  const snapshot = read.snapshot ?? read.list;
  return snapshot
    ? {
        ...snapshot,
        projectPath,
        status: "partial",
        cache: { mode: "stale-snapshot" },
        sessions: snapshot.sessions.map((row) => ({
          ...row,
          sourceUnavailable: true,
          sourceConfirmedAt: snapshot.generatedAt,
          sourceHadTerminal: Boolean(
            row.sourceHadTerminal || row.runtime?.ptyId,
          ),
          runtime: row.runtime
            ? { ...row.runtime, ptyId: undefined, acpSession: undefined }
            : undefined,
        })),
        pendingTerminals: undefined,
      }
    : {
        projectPath,
        status: "partial",
        generatedAt: new Date().toISOString(),
        sessions: [],
        sources: [],
        summary: {
          returnedSessions: 0,
          unresolvedCandidates: 0,
          incompleteCandidates: 0,
        },
        cache: { mode: "stale-snapshot" },
      };
}

export function projectLinkedRow(
  row: AgentSession,
  source: LinkedSessionSourceView,
  available = true,
): AgentSession {
  return {
    ...row,
    projectPath: row.projectPath ?? source.projectPath,
    machineName: source.machineName,
    linked: source,
    sourceUnavailable: !available,
    runtime: row.runtime
      ? {
          ...row.runtime,
          acpSession:
            row.runtime.acpSession && available
              ? {
                  ...row.runtime.acpSession,
                  lease: source.lease,
                  projectPath: source.projectPath,
                }
              : undefined,
        }
      : undefined,
  };
}

/** Recover metadata only; stale rows retain the exact last status, not a
 * fabricated completion, and never expose a usable terminal or lease. */
function rows(
  read: LinkedSessionSourceRead,
  source: LinkedSessionSourceView,
  prior?: Pick<AgentSessionsListResult, "sessions"> | null,
): AgentSession[] {
  const live = read.list?.sessions ?? [];
  const previous =
    read.snapshot?.sessions ??
    (read.error === "addressDenied"
      ? []
      : (prior?.sessions ?? []).filter(
          (row) =>
            row.linked?.groupId === source.groupId &&
            row.linked?.originAdmission === source.originAdmission &&
            row.linked?.targetAdmission === source.targetAdmission &&
            row.linked?.address.machineId === source.address.machineId &&
            row.linked.address.projectId === source.address.projectId &&
            (!source.participantId ||
              row.owner?.participantId === source.participantId),
        ));
  const seen = new Set(live.map((row) => row.id));
  const projectPath = read.projectPath ?? read.snapshot?.projectPath;
  const project = source.address;
  const result = live.map((row) =>
    projectLinkedRow(
      { ...row, projectPath: row.projectPath ?? projectPath },
      source,
    ),
  );
  const confirmed = new Set(read.confirmedSources);
  return [
    ...result,
    ...previous
      .filter(
        (row) =>
          !seen.has(row.id) &&
          row.owner?.machineId === project.machineId &&
          !confirmed.has(row.source),
      )
      .map((row) =>
        projectLinkedRow(
          { ...row, projectPath: row.projectPath ?? projectPath },
          {
            ...source,
            available: false,
            lease: undefined,
            hostNativeOpen: false,
            confirmedAt: read.snapshot?.generatedAt ?? row.linked?.confirmedAt,
          },
          false,
        ),
      ),
  ];
}

/** The first active read after a role switch does not own the previous
 * passive list. Apply the same exact-source rules to its presentation only. */
export function unconfirmedLinkedRows(
  result: AgentSessionsListResult,
  previous: AgentSession[],
): AgentSession[] {
  return (result.linkedSources ?? []).flatMap((source) => {
    const confirmedSources = source.confirmedWithoutSnapshot;
    if (!confirmedSources) return [];
    const listed = new Set(
      result.sessions
        .filter(
          (row) =>
            row.linked &&
            sourceAddressKey(row.linked.address) ===
              sourceAddressKey(source.address),
        )
        .flatMap((row) => [row.id, ...(row.aliasIds ?? [])]),
    );
    return rows({ available: false, confirmedSources }, source, {
      sessions: previous,
    }).filter((row) => !listed.has(row.id));
  });
}

/** There is still one catalogue owner. This composition annotates the
 * source of each row and preserves the individual read proofs it consumed. */
export async function mergeLinkedCatalog(
  baseRead: AgentSessionsListResult | Promise<AgentSessionsListResult>,
  group: LinkedCatalogGroup,
  passive: boolean,
  force: boolean,
  admit: (source: LinkedSessionSourceView) => boolean,
  readSource = getLinkedSessionSource,
  prior?: Pick<AgentSessionsListResult, "sessions"> | null,
  activate = false,
): Promise<AgentSessionsListResult> {
  const targets = group.choices.filter(
    (choice) =>
      sourceAddressKey(choice.address) !== sourceAddressKey(group.origin),
  );
  const readsTask = Promise.all(
    targets.map(async (choice) => {
      let read: LinkedSessionSourceRead;
      try {
        read = await readSource(
          {
            groupId: group.groupId,
            origin: group.origin,
            target: choice.address,
            originAdmission: group.admissions?.find(
              (a) =>
                sourceAddressKey(a.address) === sourceAddressKey(group.origin),
            )?.token,
            targetAdmission: group.admissions?.find(
              (a) =>
                sourceAddressKey(a.address) ===
                sourceAddressKey(choice.address),
            )?.token,
          },
          passive,
          force,
          activate && !passive,
        );
      } catch {
        read = { available: false };
      }
      const source: LinkedSessionSourceView = {
        address: choice.address,
        confirmedWithoutSnapshot:
          !read.snapshot && read.error !== "addressDenied"
            ? (read.confirmedSources ?? [])
            : undefined,
        groupId: group.groupId,
        originAdmission: group.admissions?.find(
          (a) => sourceAddressKey(a.address) === sourceAddressKey(group.origin),
        )?.token,
        targetAdmission: group.admissions?.find(
          (a) =>
            sourceAddressKey(a.address) === sourceAddressKey(choice.address),
        )?.token,
        machineName: choice.machineName,
        projectPath:
          read.projectPath ??
          read.snapshot?.projectPath ??
          choice.project?.path,
        participantId:
          read.list?.owner?.participantId ??
          read.snapshot?.owner?.participantId,
        lease: read.lease,
        available: read.available,
        confirmedAt: read.available
          ? read.list?.generatedAt
          : read.snapshot?.generatedAt,
        spaces: read.spaces ?? undefined,
        capabilities: read.capabilities,
        hostNativeOpen: read.available && Boolean(read.lease) && read.hostNativeOpen === true,
        instanceId: read.instanceId ?? read.list?.terminalInstanceId,
        generation: read.generation,
      };
      if (!admit(source)) {
        if (read.lease) void releaseLinkedSession(read.lease).catch(() => {});
        throw new Error("Session source changed");
      }
      return { read, source };
    }),
  );
  const [base, reads] = await Promise.all([baseRead, readsTask]);
  const ownName = group.choices.find(
    (choice) =>
      sourceAddressKey(choice.address) === sourceAddressKey(group.origin),
  )?.machineName;
  const baseRows = base.sessions.map((row) => ({
    ...row,
    machineName: ownName ?? row.machineName,
  }));
  const sessions = [
    ...baseRows,
    ...reads.flatMap(({ read, source }) => rows(read, source, prior)),
  ];
  return {
    ...base,
    sessions,
    linkedSources: reads.map((r) => r.source),
    sourceLists: [
      base,
      ...reads.flatMap(({ read, source }) =>
        read.list
          ? [
              {
                ...read.list,
                linkedSources: [source],
                sessions: rows(read, source, prior),
              },
            ]
          : [],
      ),
    ],
    pendingTerminals: [
      ...(base.pendingTerminals ?? []),
      ...reads.flatMap(({ read, source }) =>
        (read.list?.pendingTerminals ?? []).map((terminal) => ({
          ...terminal,
          linked: source,
        })),
      ),
    ],
    status:
      base.status === "partial" ||
      reads.some(({ read }) => !read.available || read.list?.status !== "ok")
        ? "partial"
        : "ok",
    summary: { ...base.summary, returnedSessions: sessions.length },
  };
}
