import type { HTMLAttributes } from "react";
import { useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { Database, Folder } from "lucide-react";
import { Button } from "@/components/ui/button";
import { cn } from "@/shared/lib/utils";
import { pageNameConflictDisplayPath } from "@/features/page/page-api";
import { CardPropertyFlow } from "../card-property-flow";
import { CollectionItemContextMenuItems } from "../item-context-menu";
import { PageTitleIcon } from "../page-title-icon";
import { CollectionPresentationGalleryCard } from "../presentation-gallery-card";
import { GalleryCover } from "./gallery-cover";
import type { GalleryCardProps } from "./types";
import * as m from "@/paraglide/messages.js";

export function SortableGalleryCard(props: GalleryCardProps) {
  const {
    attributes,
    listeners,
    setNodeRef,
    transform,
    transition,
    isDragging,
  } = useSortable({
    id: props.item.path,
    disabled: props.disabledReorder,
    data: {
      type: "gallery-card",
      itemPath: props.item.path,
    },
  });

  return (
    <div
      ref={setNodeRef}
      style={{
        transform: CSS.Transform.toString(transform),
        transition,
      }}
      className={cn("h-full", isDragging && "opacity-45")}
    >
      <GalleryCardContent
        {...props}
        dragAttributes={attributes as HTMLAttributes<HTMLDivElement>}
        dragListeners={listeners as HTMLAttributes<HTMLDivElement> | undefined}
      />
    </div>
  );
}

function GalleryCardContent({
  item,
  cover,
  cardFields,
  properties,
  coverFit,
  coverAspect,
  spacePath,
  projectPath,
  actors,
  nestedCollection,
  folder,
  disabledReorder,
  focused,
  dragAttributes,
  dragListeners,
  cardRef,
  onRequestActors,
  onUpdateField,
  onOpen,
  onOpenNestedCollection,
  onOpenPath,
  onFocusCard,
  onKeyboardMove,
}: GalleryCardProps & {
  dragAttributes: HTMLAttributes<HTMLDivElement>;
  dragListeners?: HTMLAttributes<HTMLDivElement>;
}) {
  const showTitle = cardFields.includes("title");
  const showIcon = cardFields.includes("icon");
  const showDescription = cardFields.includes("description");
  const conflictPath = pageNameConflictDisplayPath(item);

  return (
    <CollectionPresentationGalleryCard
      {...(!disabledReorder ? dragAttributes : {})}
      {...(!disabledReorder ? dragListeners : {})}
      cardRef={cardRef}
      tabIndex={0}
      data-gallery-card-path={item.path}
      density="compact"
      selected={focused}
      className={cn(!disabledReorder && "active:cursor-grabbing")}
      cover={
        <GalleryCover
          cover={cover}
          coverFit={coverFit}
          coverAspect={coverAspect}
          projectPath={projectPath ?? null}
          spacePath={spacePath}
        />
      }
      overlays={
        <PageKindMarker
          folder={folder}
          nestedCollection={nestedCollection}
          onOpenNested={() => onOpenNestedCollection(item)}
        />
      }
      leading={
        showIcon ? (
          <PageTitleIcon
            icon={item.meta.icon}
            className="h-5 min-w-4 text-sm leading-5"
          />
        ) : undefined
      }
      title={showTitle ? item.meta.title : undefined}
      description={
        conflictPath ??
        (showDescription && item.meta.description
          ? item.meta.description
          : undefined)
      }
      properties={
        <CardPropertyFlow
          item={item}
          properties={properties}
          actors={actors}
          relationContext={{
            spacePath,
            projectPath,
            currentFilePath: item.path,
            onOpenPath,
          }}
          className="gap-x-1.5 gap-y-1 pt-0.5"
          onRequestActors={onRequestActors}
          onUpdateField={onUpdateField}
        />
      }
      contextMenu={
        <CollectionItemContextMenuItems
          item={item}
          nestedCollection={nestedCollection}
          onOpenInPeek={() => onOpen(item, nestedCollection)}
        />
      }
      contextMenuClassName="w-48"
      onFocusCard={() => onFocusCard(item.path)}
      onMoveFocus={(key) => onKeyboardMove(item.path, key)}
      onOpen={() => onOpen(item, nestedCollection)}
    />
  );
}

function PageKindMarker({
  folder,
  nestedCollection,
  onOpenNested,
}: {
  folder: boolean;
  nestedCollection: boolean;
  onOpenNested: () => void;
}) {
  if (nestedCollection) {
    return (
      <Button
        type="button"
        variant="secondary"
        size="icon-xs"
        data-gallery-interactive
        className="absolute right-2 top-2 z-10 shadow-sm"
        onPointerDown={(event) => event.stopPropagation()}
        onClick={(event) => {
          event.stopPropagation();
          onOpenNested();
        }}
      >
        <Database />
        <span className="sr-only">{m.table_open_nested_collection()}</span>
      </Button>
    );
  }
  if (!folder) return null;
  return (
    <span
      className="absolute right-2 top-2 z-10 grid size-6 place-items-center rounded-md bg-background/80 text-muted-foreground shadow-sm backdrop-blur"
      aria-hidden
    >
      <Folder />
    </span>
  );
}
