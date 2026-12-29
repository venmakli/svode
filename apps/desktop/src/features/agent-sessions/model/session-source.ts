import type { AgentSessionSourceReport, AgentSessionsListResult } from "../api";

export function isCompleteSessionSource(
  report: AgentSessionSourceReport,
): boolean {
  return (
    report.status === "ok" &&
    report.counts.incompleteCandidates === 0 &&
    report.counts.unresolvedCandidates === 0 &&
    !report.diagnostics.some(
      ({ code }) =>
        code === "acp-list-truncated" || code === "acp-list-skipped",
    )
  );
}

// The caller has already resolved aliases and launch handoffs. Only the
// origin list, never a linked copy with the same agent, can settle this gap.
export function hasCompleteLocalSessionRead(
  catalog: AgentSessionsListResult,
  sessionId: string,
): boolean {
  const origin = catalog.sourceLists ? catalog.sourceLists[0] : catalog;
  if (!origin || origin.cache.mode !== "current") return false;
  const source = sessionId.slice(0, sessionId.indexOf(":"));
  const reports = origin.sources.filter((report) => report.source === source);
  // A different stale source makes the whole list partial.
  if (
    origin.status === "partial" &&
    !origin.sources.some((report) => report.status === "stale")
  )
    return false;
  return (
    reports.length > 0 &&
    reports.every(
      (report) => Boolean(report.readAt) && isCompleteSessionSource(report),
    )
  );
}
