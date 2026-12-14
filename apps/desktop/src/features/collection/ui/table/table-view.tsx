import {
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import { sortableKeyboardCoordinates } from "@dnd-kit/sortable";
import { getCoreRowModel, useReactTable } from "@tanstack/react-table";
import { Table } from "@/components/ui/table";
import { detailPageViewClassName } from "@/shared/ui/page-layout";
import { isEditableTarget } from "../../hooks/is-editable-target";
import { useTableViewRuntime } from "../../hooks/table/use-table-view-runtime";
import { EmptyTableBody } from "./table-empty-state";
import { TableFooterComposer } from "./table-footer-composer";
import { TableHeaderRow } from "./table-header-row";
import { TableRowsBody } from "./table-rows-body";
import { ErrorState, LoadingTable } from "./table-shell";
import { CollectionTableShell } from "./table-presentation";
import type { TableViewProps } from "./types";
import { useTableColumns } from "./use-table-columns";
import * as m from "@/paraglide/messages.js";

export function TableView(props: TableViewProps) {
  const {
    readOnly,
    view,
    query,
    schema,
    properties,
    collectionPath,
    spacePath,
    projectPath,
    searchQuery,
    filters,
    onClearSearch,
    onActivateItem,
    onOpenNestedPeek,
    onOpenNestedCollection,
    onOpenPath,
    onOpenRelationTarget,
    onSchemaChange,
  } = props;
  const runtime = useTableViewRuntime(props);

  const tableColumns = useTableColumns({
    readOnly,
    visibleFields: runtime.visibleFields,
    schema,
    properties,
    view,
    query,
    collectionPath,
    spacePath,
    projectPath,
    columnSizing: runtime.columnSizing,
    editing: runtime.editing,
    openColumn: runtime.openColumn,
    items: runtime.items,
    expanded: runtime.expanded,
    nestedCollectionPaths: runtime.nestedCollectionPaths,
    showNested: runtime.showNested,
    actors: runtime.actors,
    setEditing: runtime.setEditing,
    setOpenColumn: runtime.setOpenColumn,
    setExpanded: runtime.setExpanded,
    onSchemaChange,
    onUpdateViewPatch: runtime.updateViewPatch,
    onOpenNestedCollection,
    onOpenPath,
    onOpenRelationTarget,
    onRequestActors: runtime.loadActors,
    onCommitField: (item, column, value) =>
      void runtime.commitField(item, column, value),
  });

  // eslint-disable-next-line react-hooks/incompatible-library -- TanStack Table intentionally returns an imperative table instance for this view.
  const table = useReactTable({
    data: runtime.rows,
    columns: tableColumns,
    getCoreRowModel: getCoreRowModel(),
    columnResizeMode: "onChange",
    state: { columnSizing: runtime.columnSizing },
    onColumnSizingChange: runtime.setColumnSizing,
  });

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, {
      coordinateGetter: sortableKeyboardCoordinates,
    }),
  );

  // Keep the existing empty action in place. Never paint rows from the
  // previous query while the new participant settings are unresolved.
  if (
    runtime.awaitingQuery &&
    (runtime.loading || runtime.error || runtime.items.length > 0)
  ) {
    return (
      <div className="px-6 py-3 text-sm text-muted-foreground" role="status">
        {m.view_query_personal_loading()}
      </div>
    );
  }
  if (runtime.loading) {
    return <LoadingTable fields={runtime.visibleFields} schema={schema} />;
  }
  if (runtime.error) return <ErrorState title={m.table_error_title()} />;

  const noRows = runtime.filteredTopLevel.length === 0;

  return (
    <div className={detailPageViewClassName}>
      <CollectionTableShell
        onKeyDown={(event) => {
          if (isEditableTarget(event.target)) return;
          if (readOnly) return;
          if (
            event.ctrlKey &&
            !event.shiftKey &&
            event.key.toLowerCase() === "n"
          ) {
            event.preventDefault();
            runtime.openComposer(false);
            return;
          }
        }}
      >
        <Table
          className="min-w-full table-auto"
          style={{ minWidth: table.getTotalSize() + 62, width: "100%" }}
        >
          <TableHeaderRow
            readOnly={readOnly}
            table={table}
            columns={schema.columns}
            onAddColumn={(type) => void runtime.handleAddColumn(type)}
          />
          {noRows ? (
            <EmptyTableBody
              colSpan={runtime.visibleFields.length + 2}
              filtered={Boolean(searchQuery) || filters.length > 0}
              readOnly={readOnly}
              onCreate={() => runtime.openComposer(false)}
              onClearFilters={() => {
                onClearSearch?.();
                query.setLocalQuery({ filter: [] });
              }}
            />
          ) : (
            <TableRowsBody
              table={table}
              sensors={sensors}
              sortedItems={runtime.filteredTopLevel}
              hasSort={runtime.hasSort}
              readOnly={readOnly}
              actors={runtime.actors}
              spacePath={spacePath}
              projectPath={projectPath}
              onActivateItem={onActivateItem}
              onOpenNestedPeek={onOpenNestedPeek ?? onActivateItem}
              focusedPath={runtime.focusedPath}
              onFocusRow={runtime.setFocusedPath}
              onOpenPath={onOpenPath}
              onOpenRelationTarget={onOpenRelationTarget}
              onDragEnd={(event) => {
                if (!readOnly) void runtime.handleDragEnd(event);
              }}
              density={runtime.density}
              wrapText={runtime.wrapText}
            />
          )}
          <TableFooterComposer
            readOnly={readOnly}
            colSpan={runtime.visibleFields.length + 2}
            itemCount={runtime.filteredTopLevel.length}
            footerRef={runtime.footerRef}
            inputRef={runtime.footerInputRef}
            open={runtime.composerOpen}
            value={runtime.composerValue}
            onOpen={runtime.openComposer}
            onCancel={runtime.cancelComposer}
            onValueChange={runtime.setComposerValue}
            onCreate={(asFolder) => void runtime.handleCreate(asFolder)}
          />
        </Table>
      </CollectionTableShell>
    </div>
  );
}
