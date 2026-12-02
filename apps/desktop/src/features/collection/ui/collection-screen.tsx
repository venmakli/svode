import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import {
  projectRuntimeAvailable,
  useProjectConnection,
} from "@/features/runtime-connection/connection";
import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type Dispatch,
  type SetStateAction,
} from "react";
import {
  normalizeSchema,
  type CollectionSchema,
  type RelationOpenTarget,
} from "@/features/properties";
import { useOpenPage } from "@/features/page/navigation";
import { useOpenScopeOwner } from "@/features/artifact";
import type { Page } from "@/features/page";
import { handleStructuralError } from "@/features/page/detail";
import { useOptionalPageDetailContext } from "@/features/page/scope-surface";
import type { ScopePeekRenderer } from "@/features/scope-surfaces";
import {
  useGitPathInConflict,
  type GitSaveScopeTreeNode,
} from "@/features/git/app-shell";
import { SchemaConflict } from "./schema-conflict";
import { useSignalUserEdit } from "@/features/navigation";
import { useSpace, useSpaceNames } from "@/features/space";
import { ContentDeleteDialog } from "@/features/content-actions";
import { useViewQuery } from "../query/hooks";
import { DeleteViewDialog } from "./delete-view-dialog";
import { PagePeekSheet } from "./page-peek-sheet";
import { handleError } from "../hooks/error-feedback";
import { CollectionSkeleton } from "./skeleton";
import { definePageCollection } from "../persisted/page-collection-definition";
import { CollectionHost } from "./collection-host";
import { CollectionItemMenuProvider } from "./item-context-menu";
import { CollectionTabStrip } from "./view-tabs";
import { ViewActionBar } from "./view-action-bar";
import {
  useCollectionItemActions,
  useCollectionItemDelete,
  useCollectionItemMenu,
  useCollectionActiveTab,
  useCollectionKeyboardShortcuts,
  useCollectionSaveShortcuts,
  useCollectionRefreshEvents,
  useCollectionSchemaState,
  useCollectionTemplates,
  useCollectionViewActions,
  useCollectionViewCreateFocus,
} from "../hooks";
import {
  collectionPathFor,
  readmePathFor,
  viewName,
  viewType,
} from "../lib/utils";
import type {
  CollectionRouteState,
  PagePeekTarget,
  SettingsPane,
} from "../model";
import type { CollectionView } from "../query/model";
import * as m from "@/paraglide/messages.js";

interface CollectionScreenProps {
  readOnly?: boolean;
  spacePath: string;
  projectPath?: string | null;
  pagePath: string;
  spaceId: string;
  routeState?: CollectionRouteState;
}

const EMPTY_SAVE_SCOPE_TREE: readonly GitSaveScopeTreeNode[] = [];

export interface CollectionViewsSurfaceProps extends CollectionScreenProps {
  renderPeek: ScopePeekRenderer;
}

export function CollectionViewsSurface({
  readOnly: repositoryReadOnly = false,
  spacePath,
  projectPath,
  pagePath,
  spaceId,
  routeState,
  renderPeek,
}: CollectionViewsSurfaceProps) {
  const itemContext = useOptionalPageDetailContext();
  const collectionPath = useMemo(() => collectionPathFor(pagePath), [pagePath]);
  const previousCollectionPath = collectionPathHandoffFromItem(
    itemContext?.pathHandoff ?? null,
    collectionPath,
  );
  const readmePath = readmePathFor(collectionPath);
  const schemaPath = collectionPath
    ? `${collectionPath}/schema.yaml`
    : "schema.yaml";
  const schemaInConflict = useGitPathInConflict(spacePath, schemaPath);
  const openPage = useOpenPage();
  const openScopeOwner = useOpenScopeOwner();
  const openPath = useCallback(
    (path: string, targetSpaceId?: string | null) =>
      openPage(path, targetSpaceId ?? spaceId),
    [openPage, spaceId],
  );
  const saveScopeTree = useSpace(
    (state) => state.fileTrees[spaceId] ?? EMPTY_SAVE_SCOPE_TREE,
  );
  const {
    schema,
    setSchema: applySchema,
    loading,
    schemaError,
    runtimeUnavailable,
    refreshSchema,
  } = useCollectionSchemaState({
    spacePath,
    collectionPath,
    previousCollectionPath,
  });
  const remote = isRemoteCopyKey(projectPath);
  const { status } = useProjectConnection(
    remote ? (projectPath ?? null) : null,
  );
  const readOnly =
    repositoryReadOnly ||
    runtimeUnavailable ||
    (remote && !projectRuntimeAvailable(status));
  // Schema and saved views change only by user mutations.
  const signalUserEdit = useSignalUserEdit();
  const setSchema = useCallback<
    Dispatch<SetStateAction<CollectionSchema | null>>
  >(
    (next) => {
      applySchema(next);
      signalUserEdit();
    },
    [applySchema, signalUserEdit],
  );
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsPane, setSettingsPane] = useState<SettingsPane>("main");
  const [renameValue, setRenameValue] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [peekTarget, setPeekTarget] = useState<PagePeekTarget | null>(null);
  const spaceName = useSpaceNames();
  const { itemsVersion, refreshItems, createItem, duplicateItem, deleteItem } =
    useCollectionItemActions({
      schema,
      spacePath,
      projectPath,
      collectionPath,
      spaceId,
      openPage,
    });
  const itemDelete = useCollectionItemDelete({
    readOnly,
    spacePath,
    projectPath,
    deleteItem,
  });
  const cancelItemDelete = itemDelete.cancelDelete;
  useCollectionRefreshEvents({
    spacePath,
    collectionPath,
    refreshSchema,
    refreshItems,
  });

  const openPeek = useCallback((page: Page, nested = false) => {
    setPeekTarget({ page, nested });
  }, []);
  const itemMenu = useCollectionItemMenu({
    readOnly,
    spacePath,
    projectPath,
    spaceId,
    refreshItems,
    openPeek: (page, options) =>
      setPeekTarget({ page, nested: false, focusTitle: options?.focusTitle }),
    duplicateItem,
    requestItemDelete: itemDelete.requestItemDelete,
  });

  const views = useMemo(
    () =>
      ((schema?.views ?? []) as CollectionView[]).filter((view) =>
        viewName(view),
      ),
    [schema],
  );
  const { activeTab, selectTab } = useCollectionActiveTab({
    collectionPath,
    routeState,
    schema,
    views,
  });
  const activeView = views.find((view) => view.name === activeTab) ?? null;
  const definition = useMemo(
    () =>
      definePageCollection({
        collectionPath,
        onActivate: (page) => openPeek(page),
        schema: schema ?? { columns: [], views: [] },
        views,
      }),
    [collectionPath, openPeek, schema, views],
  );
  const { focusActiveViewCreate, requests: createRequests } =
    useCollectionViewCreateFocus(activeView);
  const query = useViewQuery({
    spacePath,
    projectPath,
    collectionPath,
    viewName: activeView?.name ?? "",
    schema: schema ?? { columns: [], views: [] },
    view: activeView,
  });

  useEffect(() => {
    queueMicrotask(() => {
      setSearchOpen(false);
      setSearchQuery("");
      setSettingsOpen(false);
    });
  }, [activeTab]);

  useEffect(() => {
    if (!readOnly) return;
    queueMicrotask(() => {
      if (!isLocalQueryPane(settingsPane)) setSettingsOpen(false);
      setDeleteOpen(false);
      cancelItemDelete();
    });
  }, [cancelItemDelete, readOnly, settingsPane]);

  useEffect(() => {
    if (!activeView) return;
    queueMicrotask(() => setRenameValue(activeView.name));
  }, [activeView]);

  const {
    addView,
    autoConfigForType,
    updateView,
    renameActiveView,
    duplicateActiveView,
    deleteActiveView,
    reorder,
    moveActive,
  } = useCollectionViewActions({
    schema,
    setSchema,
    views,
    activeView,
    renameValue,
    collectionPath,
    spacePath,
    projectPath,
    selectTab,
    setSettingsPane,
    setSettingsOpen,
    setDeleteOpen,
  });
  const {
    loadTemplatesForMenu,
    createTemplateForMenu,
    instantiateTemplateForMenu,
    editTemplate,
    setDefaultTemplateForMenu,
    duplicateTemplateForMenu,
    deleteTemplateForMenu,
    reorderTemplatesForMenu,
    duplicateTemplateItem,
  } = useCollectionTemplates({
    schema,
    setSchema,
    setPeekTarget,
    refreshItems,
    spacePath,
    projectPath,
    collectionPath,
    spaceId,
    openPage,
  });

  const openRelationPeek = useCallback(
    (target: RelationOpenTarget) => {
      const title = target.title.trim() || target.path;
      setPeekTarget({
        page: {
          path: target.path,
          body: "",
          meta: {
            title,
            icon: target.icon ?? null,
            created: "",
            updated: "",
            extra: {},
          },
        },
        nested: false,
        spaceId: target.spaceId ?? spaceId,
        spacePath: target.spacePath ?? spacePath,
        projectPath,
      });
    },
    [projectPath, spaceId, spacePath],
  );

  useCollectionKeyboardShortcuts({
    activeTab,
    views,
    selectTab,
    moveActive,
    focusActiveViewCreate,
    createItem,
    readOnly,
  });
  useCollectionSaveShortcuts({
    projectPath,
    readmePath,
    saveScopeTree,
    spacePath,
    readOnly,
  });

  if (loading) {
    return (
      <div className="flex min-h-full flex-col">
        <CollectionSkeleton />
      </div>
    );
  }

  if (schemaInConflict) {
    return <SchemaConflict spacePath={spacePath} schemaPath={schemaPath} />;
  }

  if (!schema || (schemaError && !runtimeUnavailable)) {
    return (
      <div className="flex min-h-full flex-col">
        <div className="flex h-full flex-col gap-4 p-6">
          <div className="rounded-lg border border-destructive/30 bg-destructive/5 p-4 text-sm">
            <div className="font-medium">
              {runtimeUnavailable
                ? m.runtime_error_remote_surface_unavailable()
                : m.collection_invalid_schema()}
            </div>
            <div className="mt-1 text-muted-foreground">{schemaError}</div>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="flex min-h-full flex-col">
      {runtimeUnavailable && schemaError && (
        <div className="px-6 py-2 text-sm text-muted-foreground" role="status">
          {schemaError}
        </div>
      )}
      <CollectionItemMenuProvider value={itemMenu}>
        <CollectionHost
          activePresentationId={activeTab}
          definition={definition}
          onActivePresentationChange={selectTab}
          tabs={
            <CollectionTabStrip
              activeTab={activeTab}
              addViewOptions={[
                { type: "table", label: m.collection_view_type_table() },
                { type: "board", label: m.collection_view_type_board() },
                { type: "calendar", label: m.collection_view_type_calendar() },
                { type: "list", label: m.collection_view_type_list() },
                { type: "gallery", label: m.collection_view_type_gallery() },
              ]}
              addViewLabel={m.collection_add_view()}
              manageViewsLabel={m.collection_manage_views()}
              moreViewsLabel={m.collection_more_views()}
              readOnly={readOnly}
              views={views}
              onAddView={(type) => {
                if (!readOnly) void addView(type).catch(handleError);
              }}
              onReorderViews={(order) =>
                readOnly ? blockReadOnly() : reorder(order)
              }
              onTabChange={selectTab}
            />
          }
          actions={
            activeTab ? (
              <ViewActionBar
                searchOpen={searchOpen}
                searchQuery={searchQuery}
                settingsOpen={settingsOpen}
                settingsPane={settingsPane}
                activeView={activeView}
                renameValue={renameValue}
                schema={schema}
                query={query}
                collectionPath={collectionPath}
                spacePath={spacePath}
                projectPath={projectPath}
                readOnly={readOnly}
                onSearchOpenChange={setSearchOpen}
                onSearchQueryChange={setSearchQuery}
                onSettingsOpenChange={setSettingsOpen}
                onSettingsPaneChange={setSettingsPane}
                onRenameValueChange={setRenameValue}
                onRename={() =>
                  readOnly ? blockReadOnly() : renameActiveView()
                }
                onUpdateView={(name, patch) =>
                  readOnly ? blockReadOnly() : updateView(name, patch)
                }
                onDuplicateView={() =>
                  readOnly ? blockReadOnly() : duplicateActiveView()
                }
                onDeleteViewRequest={() => {
                  if (!readOnly) setDeleteOpen(true);
                }}
                onSchemaChange={(nextSchema) => {
                  if (!readOnly) setSchema(normalizeSchema(nextSchema));
                }}
                autoConfigForType={autoConfigForType}
                onLoadTemplates={loadTemplatesForMenu}
                onCreateTemplate={createTemplateForMenu}
                onInstantiateTemplate={instantiateTemplateForMenu}
                onEditTemplate={editTemplate}
                onSetDefaultTemplate={setDefaultTemplateForMenu}
                onDuplicateTemplate={duplicateTemplateForMenu}
                onDeleteTemplate={deleteTemplateForMenu}
                onReorderTemplates={reorderTemplatesForMenu}
                onCreatePage={(asFolder) => {
                  if (focusActiveViewCreate(asFolder)) return;
                  void createItem(asFolder).catch((error) =>
                    handleStructuralError(error, spaceName(spacePath)),
                  );
                }}
              />
            ) : null
          }
          presentation={
            activeView
              ? {
                  readOnly,
                  view: activeView,
                  query,
                  schema,
                  collectionPath,
                  previousCollectionPath,
                  projectPath,
                  spacePath,
                  searchQuery,
                  refreshToken: itemsVersion,
                  calendarScope: routeState?.calendarScope,
                  createRequest: createRequests[viewType(activeView)],
                  onClearSearch: () => setSearchQuery(""),
                  onOpenNestedPeek: (itemToOpen) => openPeek(itemToOpen, true),
                  onOpenNestedCollection: (itemToOpen) =>
                    openScopeOwner({
                      kind: "collection",
                      path: itemToOpen.path,
                      spaceId,
                    }),
                  onOpenFullPage: (page) => openPage(page.path, spaceId),
                  onOpenPath: openPath,
                  onOpenRelationTarget: openRelationPeek,
                  onSchemaChange: (nextSchema) => {
                    if (!readOnly) setSchema(normalizeSchema(nextSchema));
                  },
                  onUpdateView: (name, patch) => {
                    if (readOnly) {
                      return Promise.reject(
                        new Error(m.repository_work_status_read_only()),
                      );
                    }
                    return updateView(name, patch);
                  },
                  onCalendarScopeChange: routeState?.onCalendarScopeChange,
                  onCreatePage: (title, asFolder, contextualDefaults) => {
                    if (readOnly) {
                      return Promise.reject(
                        new Error(m.repository_work_status_read_only()),
                      );
                    }
                    return createItem(
                      asFolder,
                      title,
                      false,
                      contextualDefaults,
                    );
                  },
                }
              : null
          }
        />
      </CollectionItemMenuProvider>

      <DeleteViewDialog
        open={!readOnly && deleteOpen}
        onOpenChange={setDeleteOpen}
        onDeleteView={() => void deleteActiveView().catch(handleError)}
      />
      <ContentDeleteDialog {...itemDelete.dialog} />
      <PagePeekSheet
        readOnly={readOnly}
        target={peekTarget}
        spacePath={spacePath}
        projectPath={projectPath}
        spaceId={spaceId}
        onOpenChange={(open) => {
          if (!open) setPeekTarget(null);
        }}
        onOpenPath={openPath}
        onConvertedPage={(nextItem, nested) => {
          setPeekTarget((current) =>
            current ? { ...current, page: nextItem, nested } : null,
          );
          refreshItems();
        }}
        onDuplicatePage={(itemToDuplicate) => {
          setPeekTarget(null);
          const itemSpacePath = peekTarget?.spacePath ?? spacePath;
          void duplicateItem(itemToDuplicate, {
            spacePath: itemSpacePath,
            projectPath: peekTarget?.projectPath ?? projectPath,
            spaceId: peekTarget?.spaceId ?? spaceId,
          }).catch((error) =>
            handleStructuralError(error, spaceName(itemSpacePath)),
          );
        }}
        onDeletePage={(itemToDelete) => {
          const template = peekTarget?.template;
          setPeekTarget(null);
          itemDelete.requestPeekDelete(
            itemToDelete,
            {
              spacePath: peekTarget?.spacePath ?? spacePath,
              projectPath: peekTarget?.projectPath ?? projectPath,
              spaceId: peekTarget?.spaceId ?? spaceId,
            },
            template,
          );
        }}
        onSetTemplateDefault={setDefaultTemplateForMenu}
        onDuplicateTemplate={duplicateTemplateItem}
        renderPeek={renderPeek}
      />
    </div>
  );
}

function isLocalQueryPane(pane: SettingsPane) {
  return (
    pane === "filter" ||
    pane === "filterField" ||
    pane === "filterEditor" ||
    pane === "sort" ||
    pane === "sortField" ||
    pane === "sortEditor" ||
    pane === "group"
  );
}

function blockReadOnly(): Promise<void> {
  return Promise.resolve();
}

function collectionPathHandoffFromItem(
  handoff: { previousPath: string; path: string } | null,
  collectionPath: string,
) {
  if (!handoff || collectionPathFor(handoff.path) !== collectionPath) {
    return null;
  }
  return collectionPathFor(handoff.previousPath);
}
