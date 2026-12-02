import { Settings } from "lucide-react";
import { Button } from "@/components/ui/button";
import { cn } from "@/shared/lib/utils";
import { MultiPanePopover } from "@/shared/ui/multi-pane-popover";
import { personalQueryStatusNotice } from "@/features/collection/query/model";
import type {
  CollectionView,
  UseViewQueryResult,
  ViewType,
} from "@/features/collection/query/model";
import type { CollectionSchema } from "@/features/properties";
import {
  ColumnTypeChangeDialog,
  propertyAddTypePane,
  PropertyTypeMenuPane,
} from "@/features/properties/column-menu";
import { useCollectionActors, useViewSettingsActions } from "../hooks";
import { handleError } from "../hooks/error-feedback";
import { viewType } from "../lib/utils";
import type { SettingsPane } from "../model";
import {
  ViewSettingsLayoutPane,
  ViewSettingsMainFooter,
  ViewSettingsMainPane,
} from "./view-settings/main-pane";
import {
  ViewSettingsPropertiesPane,
  ViewSettingsPropertyEditPane,
} from "./view-settings/properties-pane";
import {
  ViewSettingsFilterEditorPane,
  ViewSettingsFilterFieldPane,
  ViewSettingsFilterPane,
  ViewSettingsGroupPane,
  ViewSettingsSortEditorPane,
  ViewSettingsSortFieldPane,
  ViewSettingsSortPane,
} from "./view-settings/query-panes";
import * as m from "@/paraglide/messages.js";

const systemFieldIds = ["title", "icon", "description", "created", "updated"];

export function ViewSettingsPopover({
  open,
  pane,
  view,
  newer,
  renameValue,
  onOpenChange,
  onPaneChange,
  onRenameValueChange,
  onRename,
  onUpdateView,
  onDuplicate,
  onDeleteRequest,
  schema,
  query,
  collectionPath,
  spacePath,
  projectPath,
  readOnly,
  onSchemaChange,
  autoConfigForType,
}: {
  open: boolean;
  pane: SettingsPane;
  view: CollectionView | null;
  /** The view depends on a newer Svode version: only rename and delete. */
  newer: boolean;
  renameValue: string;
  onOpenChange: (open: boolean) => void;
  onPaneChange: (pane: SettingsPane) => void;
  onRenameValueChange: (value: string) => void;
  onRename: () => Promise<void>;
  onUpdateView: (
    viewName: string,
    patch: Record<string, unknown>,
  ) => Promise<void>;
  onDuplicate: () => Promise<void>;
  onDeleteRequest: () => void;
  schema: CollectionSchema;
  query: UseViewQueryResult;
  collectionPath: string;
  spacePath: string;
  projectPath?: string | null;
  readOnly: boolean;
  onSchemaChange: (schema: CollectionSchema) => void;
  autoConfigForType: (type: ViewType) => Record<string, unknown>;
}) {
  const type = viewType(view);
  const visibleFieldKey = type === "table" ? "visible_fields" : "card_fields";
  const savedFields = (view?.[visibleFieldKey] as string[] | undefined) ?? [
    "title",
    ...schema.columns.map((column) => column.name),
  ];
  const { actors: queryActors, loadActors: loadQueryActors } =
    useCollectionActors(spacePath);
  const {
    addColumn,
    addColumnWithType,
    addFilterRule,
    addSortRule,
    applyFilterDraft,
    applySortDraft,
    clearFilterDraft,
    clearSortDraft,
    closeTypeChange,
    customFieldIds,
    filterDraft,
    openExistingFilter,
    openExistingSort,
    openFieldFilter,
    openFieldSort,
    openNewFilter,
    openNewSort,
    openPane,
    openProperty,
    openPropertyType,
    reorderFields,
    requestTypeChange,
    selectedProperty,
    setPane,
    sortDraft,
    toggleField,
    typeChange,
    updateFilterDraft,
    updateSortDraft,
    updateTypeSetting,
  } = useViewSettingsActions({
    view,
    schema,
    query,
    collectionPath,
    spacePath,
    projectPath,
    savedFields,
    visibleFieldKey,
    systemFieldIds,
    onOpenChange,
    onPaneChange,
    onUpdateView,
    onSchemaChange,
  });
  // A view this version cannot show offers no query to save.
  const localChanges = query.hasLocalChanges && !newer;
  const selectedColumn = schema.columns.find(
    (column) => column.name === selectedProperty,
  );
  const typeChangeColumn = typeChange
    ? schema.columns.find((column) => column.name === typeChange.field)
    : undefined;
  const filterPane = ViewSettingsFilterPane({
    schema,
    query,
    addFilterRule,
    openExistingFilter,
    onSchemaChange,
    readOnly,
  });
  const filterEditorPane = ViewSettingsFilterEditorPane({
    schema,
    query,
    filterDraft,
    queryActors,
    loadQueryActors,
    updateFilterDraft,
    applyFilterDraft,
    clearFilterDraft,
    onSchemaChange,
    readOnly,
  });
  const sortPane = ViewSettingsSortPane({
    schema,
    query,
    addSortRule,
    openExistingSort,
    onSchemaChange,
    readOnly,
  });
  const sortEditorPane = ViewSettingsSortEditorPane({
    query,
    sortDraft,
    updateSortDraft,
    applySortDraft,
    clearSortDraft,
    onSchemaChange,
    readOnly,
  });
  const groupPane = ViewSettingsGroupPane({
    schema,
    query,
    onSchemaChange,
    readOnly,
  });

  const mainPane = {
    id: "main" as const,
    notice: personalQueryStatusNotice(query.personalStatus),
    title: view?.name ?? m.collection_view(),
    content: (
      <ViewSettingsMainPane
        view={view}
        newer={newer}
        renameValue={renameValue}
        schema={schema}
        query={query}
        onRenameValueChange={onRenameValueChange}
        onRename={onRename}
        openPane={openPane}
        updateTypeSetting={updateTypeSetting}
      />
    ),
    footer: (
      <ViewSettingsMainFooter
        onDuplicate={newer ? null : onDuplicate}
        onDeleteRequest={onDeleteRequest}
      />
    ),
  };
  const panes = [
    mainPane,
    {
      id: "layout" as const,
      title: m.collection_view_type(),
      content: (
        <ViewSettingsLayoutPane
          type={type}
          view={view}
          autoConfigForType={autoConfigForType}
          onUpdateView={onUpdateView}
        />
      ),
      notice: m.collection_view_type_notice(),
    },
    {
      id: "properties" as const,
      title: m.collection_properties_label(),
      content: (
        <ViewSettingsPropertiesPane
          type={type}
          schema={schema}
          savedFields={savedFields}
          systemFieldIds={systemFieldIds}
          customFieldIds={customFieldIds}
          reorderFields={reorderFields}
          addColumn={addColumn}
          openProperty={openProperty}
          toggleField={toggleField}
        />
      ),
      notice: m.collection_properties_notice(),
    },
    propertyAddTypePane({
      id: "propertyAddType" as const,
      columns: schema.columns,
      onSelect: (propertyType) =>
        void addColumnWithType(propertyType).catch(handleError),
    }),
    {
      id: "propertyEdit" as const,
      title: selectedProperty,
      content: (
        <ViewSettingsPropertyEditPane
          selectedProperty={selectedProperty}
          savedFields={savedFields}
          schema={schema}
          query={query}
          toggleField={toggleField}
          openPropertyType={openPropertyType}
          openFieldFilter={openFieldFilter}
          openFieldSort={openFieldSort}
          spacePath={spacePath}
          collectionPath={collectionPath}
          projectPath={projectPath}
          onSchemaChange={onSchemaChange}
        />
      ),
    },
    {
      id: "propertyType" as const,
      title: m.table_column_type(),
      parent: "propertyEdit" as const,
      content: selectedColumn ? (
        <PropertyTypeMenuPane
          activeType={selectedColumn.type}
          disableActive
          onSelect={requestTypeChange}
        />
      ) : null,
      notice: m.property_dialog_change_type_desc(),
    },
    {
      id: "filter" as const,
      title: m.view_query_filter_title(),
      content: filterPane.content,
      footer: filterPane.footer,
      footerSeparator: false,
      notice: filterPane.notice,
    },
    {
      id: "filterField" as const,
      title: m.view_query_choose_property(),
      content: (
        <ViewSettingsFilterFieldPane
          schema={schema}
          openNewFilter={openNewFilter}
        />
      ),
    },
    {
      id: "filterEditor" as const,
      title: filterDraft
        ? m.view_query_filter_editor_title({ field: filterDraft.filter.field })
        : m.view_query_filter_title(),
      content: filterEditorPane.content,
      footer: filterEditorPane.footer,
      notice: filterEditorPane.notice,
    },
    {
      id: "sort" as const,
      title: m.view_query_sort_title(),
      content: sortPane.content,
      footer: sortPane.footer,
      footerSeparator: false,
      notice: sortPane.notice,
    },
    {
      id: "sortField" as const,
      title: m.view_query_choose_property(),
      content: (
        <ViewSettingsSortFieldPane schema={schema} openNewSort={openNewSort} />
      ),
    },
    {
      id: "sortEditor" as const,
      title: sortDraft
        ? m.view_query_sort_editor_title({ field: sortDraft.sort.field })
        : m.view_query_sort_title(),
      content: sortEditorPane.content,
      footer: sortEditorPane.footer,
      notice: sortEditorPane.notice,
    },
    {
      id: "group" as const,
      title: m.view_query_group_title(),
      content: groupPane.content,
      footer: groupPane.footer,
      notice: groupPane.notice,
    },
  ];

  return (
    <>
      <MultiPanePopover
        open={open}
        onOpenChange={(nextOpen) => {
          if (nextOpen && !readOnly) setPane("main");
          onOpenChange(nextOpen);
        }}
        pane={newer ? "main" : pane}
        onPaneChange={setPane}
        mainPane={readOnly ? pane : "main"}
        className="w-80 max-w-[calc(100vw-2rem)]"
        trigger={
          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            disabled={readOnly}
            className={cn(
              "relative rounded-[7px] text-muted-foreground hover:bg-accent hover:text-foreground aria-expanded:bg-transparent aria-expanded:text-muted-foreground",
              open &&
                pane === "main" &&
                "bg-accent text-accent-foreground hover:bg-accent hover:text-accent-foreground aria-expanded:bg-accent aria-expanded:text-accent-foreground",
            )}
          >
            <Settings />
            <span className="sr-only">{m.view_query_settings_title()}</span>
            {localChanges ? (
              <>
                <span
                  aria-hidden
                  data-local-query-changes
                  className="absolute top-1 right-1 size-1.5 rounded-full bg-primary"
                />
                <span className="sr-only">
                  {m.view_query_local_changes_indicator()}
                </span>
              </>
            ) : null}
          </Button>
        }
        panes={newer ? [mainPane] : panes}
      />
      {typeChange && typeChangeColumn ? (
        <ColumnTypeChangeDialog
          column={typeChangeColumn}
          requestedType={typeChange.type}
          schema={schema}
          collectionPath={collectionPath}
          spacePath={spacePath}
          projectPath={projectPath}
          onClose={closeTypeChange}
          onSchemaChange={onSchemaChange}
        />
      ) : null}
    </>
  );
}
