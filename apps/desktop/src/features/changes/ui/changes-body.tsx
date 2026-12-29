import type { ReactNode } from "react";
import { Empty, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import {
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import { useGitConflictKinds } from "@/features/git";
import type { ChangesStatus } from "../hooks/use-session-area";
import { ChangesStatusNotices } from "./changes-status-notices";
import * as m from "@/paraglide/messages.js";
import {
  useChangesAccordion,
  useChangesList,
} from "../hooks/use-changes-accordion";
import { useChangesStats } from "../hooks/use-changes-stats";
import type { ItemReader } from "../model/item-reader";
import { filterChanges, summarizeChanges } from "../model/list-summary";
import { ChangedItem } from "./changed-item";
import { ChangesItemList } from "./changes-item-list";
import { ChangesFilterSelect, ChangesSummary } from "./changes-toolbar";

export function ChangesBody({
  open,
  view,
  reader,
  name,
  after,
}: {
  open: boolean;
  view: ChangesStatus;
  reader: ItemReader;
  name: string;
  /** Shown under the list, such as the rest of a session's Space. */
  after?: ReactNode;
}) {
  const { scope, paths: statusPaths, confirmed, incomplete } = view;
  const { status } = view.snapshots[0];
  const { body, filter, onFilterChange, onFocusCapture, onBlurCapture } =
    useChangesList();
  const files = new Map(status?.files.map((file) => [file.path, file]));
  const conflicts = useGitConflictKinds(scope.spacePath, status);
  // A conflict of several paths is one item of a list, at its entry.
  const paths =
    scope.kind === "file"
      ? statusPaths
      : statusPaths.filter((path) => !conflicts.partners.has(path));
  const filtered = filterChanges(paths, files, filter);
  const accordion = useChangesAccordion(paths, filtered.paths, filter);
  const stats = useChangesStats(scope, status, paths);
  const toolbar = scope.kind !== "file" && status;
  const complete = confirmed && !incomplete;
  return (
    <>
      <SheetHeader className="shrink-0 pt-3 pr-12">
        <div
          className="flex min-h-7 items-center gap-3"
          data-changes-toolbar={toolbar ? true : undefined}
        >
          <SheetTitle>{m.changes_title()}</SheetTitle>
          {toolbar ? (
            <>
              {confirmed && (
                <ChangesSummary
                  summary={summarizeChanges(filtered.paths, stats)}
                />
              )}
              <ChangesFilterSelect
                className="ml-auto"
                filter={filter}
                onFilterChange={onFilterChange}
                counts={filtered.counts}
                confirmed={confirmed}
                incomplete={incomplete}
              />
            </>
          ) : null}
        </div>
        <SheetDescription className="truncate">{name}</SheetDescription>
        {scope.path ? (
          <p className="truncate text-xs text-muted-foreground">{scope.path}</p>
        ) : null}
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
          <ChangesStatusNotices view={view} />
          {!status ? null : paths.length === 0 ? (
            complete ? (
              <Empty>
                <EmptyHeader>
                  <EmptyTitle>{m.changes_clean()}</EmptyTitle>
                </EmptyHeader>
              </Empty>
            ) : null
          ) : scope.kind === "file" ? (
            <div data-changes-item={paths[0]}>
              <ChangedItem
                exact
                reader={reader}
                scope={scope}
                path={paths[0]}
                name={name}
                state={files.get(paths[0])!.state}
                status={status}
                expanded
                conflictKind={conflicts.kinds.get(paths[0])}
              />
            </div>
          ) : (
            <>
              {filtered.paths.length === 0 && complete ? (
                <Empty>
                  <EmptyHeader>
                    <EmptyTitle>{m.changes_filter_empty()}</EmptyTitle>
                  </EmptyHeader>
                </Empty>
              ) : null}
              <ChangesItemList
                conflictKinds={conflicts.kinds}
                accordion={accordion}
                scope={scope}
                status={status}
                stats={stats}
                reader={reader}
                ownerName={name}
              />
            </>
          )}
          {after}
        </div>
      ) : null}
    </>
  );
}
