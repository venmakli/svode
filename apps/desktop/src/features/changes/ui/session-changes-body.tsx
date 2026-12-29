import { useMemo, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Button } from "@/components/ui/button";
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import {
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import {
  gitStatusFileAt,
  useGitConflictKinds,
  type GitStatus,
} from "@/features/git";
import { useSpace } from "@/features/space";
import * as m from "@/paraglide/messages.js";
import {
  useChangesAccordion,
  useChangesList,
} from "../hooks/use-changes-accordion";
import { useChangesStats } from "../hooks/use-changes-stats";
import type { ChangesStatus } from "../hooks/use-session-area";
import type { ItemReader } from "../model/item-reader";
import {
  filterChanges,
  summarizeChanges,
  type ChangesFilter,
} from "../model/list-summary";
import type { ChangesTarget, InspectionScope } from "../model/scope";
import {
  sessionAreaParts,
  type SessionArea,
  type SessionAreaPart,
} from "../model/session-scope";
import { ChangesBody } from "./changes-body";
import { ChangesItemList } from "./changes-item-list";
import { ChangesStatusNotices } from "./changes-status-notices";
import {
  ChangesFilterSelect,
  ChangesSummary,
  changesCount,
} from "./changes-toolbar";

/**
 * The "Changes" of a chat session (Stage 11 1.7): the uncommitted files of
 * its work, by repository when it changed more than one, and under them the
 * rest of its own Space with the way to that Space.
 */
export function SessionChangesBody({
  open,
  target,
  area,
  view,
  reader,
  onShowSpace,
}: {
  open: boolean;
  target: ChangesTarget;
  area: SessionArea;
  view: ChangesStatus;
  reader: ItemReader;
  onShowSpace: () => void;
}) {
  const own = view.snapshots[0];
  const outside =
    area.outside > 0 ? (
      <div className="px-4 py-2">
        <Button
          variant="link"
          size="sm"
          className="h-auto px-0"
          data-changes-session-outside
          onClick={onShowSpace}
        >
          {m.changes_session_outside({
            name: target.name,
            count: changesCount(area.outside, own.status?.omittedFiles > 0),
          })}
        </Button>
      </div>
    ) : null;
  // The number of rows can change on each refresh. Keep each Space's list
  // mounted as long as it has rows, including when its last sibling vanishes.
  if (view.snapshots.length === 1)
    return (
      <ChangesBody
        open={open}
        view={view}
        reader={reader}
        name={m.changes_session_title()}
        after={outside}
      />
    );
  return (
    <SessionSections
      open={open}
      target={target}
      area={area}
      view={view}
      reader={reader}
      after={outside}
    />
  );
}

function SessionSections({
  open,
  target,
  area,
  view,
  reader,
  after,
}: {
  open: boolean;
  target: ChangesTarget;
  area: SessionArea;
  view: ChangesStatus;
  reader: ItemReader;
  after: ReactNode;
}) {
  const { body, filter, onFilterChange, onFocusCapture, onBlurCapture } =
    useChangesList();
  const [summary, setSummary] = useState<HTMLSpanElement | null>(null);
  const rootSpaces = useSpace((state) => state.rootSpaces);
  const childSpaces = useSpace((state) => state.spaces);
  const nameOf = (spacePath: string) =>
    [...rootSpaces, ...childSpaces].find((space) => space.path === spacePath)
      ?.name ?? (spacePath === target.spacePath ? target.name : spacePath);
  const { snapshots, confirmed, incomplete } = view;
  const statuses = new Map(snapshots.map((s) => [s.spacePath, s.status]));
  const parts = sessionAreaParts(area);
  const matching = new Set<string>();
  const counts = {
    all: view.paths.length,
    modified: 0,
    deleted: 0,
    untracked: 0,
    conflict: 0,
  };
  for (const part of parts) {
    for (const path of part.paths) {
      const file = gitStatusFileAt(statuses.get(part.spacePath), path);
      if (!file) continue;
      counts[file.state]++;
      if (filter === "all" || file.state === filter)
        matching.add(part.spacePath);
    }
  }
  return (
    <>
      <SheetHeader className="shrink-0 pt-3 pr-12">
        <div className="flex min-h-7 items-center gap-3" data-changes-toolbar>
          <SheetTitle>{m.changes_title()}</SheetTitle>
          <span ref={setSummary} className="contents" />
          {snapshots.some(({ status }) => status) && (
            <ChangesFilterSelect
              className="ml-auto"
              filter={filter}
              onFilterChange={onFilterChange}
              counts={counts}
              confirmed={confirmed}
              incomplete={incomplete}
            />
          )}
        </div>
        <SheetDescription className="truncate">
          {m.changes_session_title()}
        </SheetDescription>
      </SheetHeader>
      {open ? (
        <div
          ref={body}
          tabIndex={-1}
          className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden"
          data-changes-body
          onFocusCapture={onFocusCapture}
          onBlurCapture={onBlurCapture}
        >
          <ChangesStatusNotices view={view} nameOf={nameOf} />
          {confirmed && !incomplete && counts[filter] === 0 && (
            <Empty>
              <EmptyHeader>
                <EmptyTitle>
                  {counts.all === 0
                    ? m.changes_clean()
                    : m.changes_filter_empty()}
                </EmptyTitle>
              </EmptyHeader>
            </Empty>
          )}
          {/* Repository IDs can disappear during recovery. Keep the same
              Space mounted even when the grouping changes temporarily. */}
          {area.sections.flatMap((section) =>
            section.parts.map((part, index) => (
              <section
                key={part.spacePath}
                hidden={
                  !section.parts.some(({ spacePath }) =>
                    matching.has(spacePath),
                  )
                }
                aria-label={
                  area.sections.length > 1 ? nameOf(part.spacePath) : undefined
                }
                data-changes-session-section={
                  index === 0 ? section.repository : undefined
                }
              >
                {index === 0 && area.sections.length > 1 ? (
                  <h3
                    data-changes-session-repository
                    className="px-4 pt-3 pb-1 text-xs font-medium text-muted-foreground"
                  >
                    {nameOf(part.spacePath)}
                  </h3>
                ) : null}
                <SessionPart
                  part={part}
                  name={nameOf(part.spacePath)}
                  status={statuses.get(part.spacePath)!}
                  reader={reader}
                  filter={filter}
                  summary={confirmed && parts.length === 1 ? summary : null}
                />
              </section>
            )),
          )}
          {after}
        </div>
      ) : null}
    </>
  );
}

/** The uncommitted work of the session in one Space of a section. */
function SessionPart({
  part,
  name,
  status,
  reader,
  filter,
  summary,
}: {
  part: SessionAreaPart;
  name: string;
  status: GitStatus;
  reader: ItemReader;
  filter: ChangesFilter;
  summary: HTMLSpanElement | null;
}) {
  const scope = useMemo<InspectionScope>(
    () => ({ kind: "repository", spacePath: part.spacePath, path: "" }),
    [part.spacePath],
  );
  const conflicts = useGitConflictKinds(part.spacePath, status);
  // A conflict of several paths is one item, at its entry.
  const paths = part.paths.filter((path) => !conflicts.partners.has(path));
  const files = new Map(status.files.map((file) => [file.path, file]));
  const filtered = filterChanges(paths, files, filter);
  const accordion = useChangesAccordion(paths, filtered.paths, filter);
  const stats = useChangesStats(scope, status, paths);
  return (
    <div data-changes-session-part={part.spacePath}>
      {summary &&
        createPortal(
          <ChangesSummary summary={summarizeChanges(filtered.paths, stats)} />,
          summary,
        )}
      <ChangesItemList
        accordion={accordion}
        scope={scope}
        status={status}
        stats={stats}
        reader={reader}
        ownerName={name}
        conflictKinds={conflicts.kinds}
      />
    </div>
  );
}
