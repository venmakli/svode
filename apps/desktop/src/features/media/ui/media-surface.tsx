import { SaveCopyControl } from "@/features/file-export";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useMemo, type ReactNode } from "react";
import { ExternalLink, FileWarning, Globe, RefreshCw } from "lucide-react";

import { Button } from "@/components/ui/button";
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from "@/components/ui/empty";
import { Progress } from "@/components/ui/progress";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import {
  OpenWithControl,
  useExternalOpenGroup,
  type OpenWithGroup,
  type ExternalOpenBinding,
} from "@/features/external-open";
import * as m from "@/paraglide/messages.js";
import { PeekIdentity, PeekTopBar } from "@/shared/ui/peek-top-bar";

import {
  mediaFailureTitle,
  mediaFailureDescription,
} from "../lib/failure-label";
import { useMediaSession } from "../hooks/use-media-session";
import {
  mediaFamilyFromFormat,
  mediaDisplayName,
  mediaFormatFromPath,
  normalizeRuntimePath,
  type HeldMedia,
  type HeldMediaAction,
  type LocalMediaFile,
  type MediaFailure,
  type MediaTarget,
} from "../model/types";
import { MediaImageViewer } from "./media-image-viewer";
import { MediaPlaybackViewer } from "./media-playback-viewer";
import { MediaFamilyIcon, MediaMetadataPopover } from "./media-toolbar";

type SurfaceProps = {
  /** The "Changes" of the file in the peek top bar. */
  changes?: ReactNode;
  /** Shows the media file in a peek, with the peek top bar ending in ×. */
  onClose?: () => void;
  onOpenFullPage?: () => void;
  /** Outside a peek, hands the top bar elements to the main header. */
  renderMainHeader?: (header: {
    objectActions?: ReactNode;
    viewTools?: ReactNode;
    openWith?: OpenWithGroup;
  }) => ReactNode;
} & (
  | {
      path: string;
      projectPath: string;
      spaceId: string | null;
      spacePath: string;
    }
  | {
      /** A file outside the Space, only to view it; keep the same object. */
      file: LocalMediaFile;
    }
  | {
      /** Media the window holds, only to view it; keep the same object. */
      held: HeldMedia;
    }
);
export function MediaSurface(source: SurfaceProps) {
  const file = "file" in source ? source.file : null;
  const held = "held" in source ? source.held : null;
  const { path, projectPath, spaceId, spacePath } =
    "path" in source
      ? source
      : { path: "", projectPath: "", spaceId: null, spacePath: "" };
  const target = useMemo<MediaTarget>(
    () =>
      held
        ? { kind: "held", ...held }
        : file
          ? { kind: "local", ...file }
          : {
              path,
              projectPath,
              spaceId:
                normalizeRuntimePath(projectPath) ===
                normalizeRuntimePath(spacePath)
                  ? null
                  : spaceId,
              spacePath,
            },
    [file, held, path, projectPath, spaceId, spacePath],
  );
  const session = useMediaSession(target);
  const render = (openWith?: OpenWithGroup) => (
    <MediaContent
      {...source}
      target={target}
      session={session}
      openWith={openWith}
    />
  );
  return session.externalOpen ? (
    <WithExternalOpen binding={session.externalOpen}>{render}</WithExternalOpen>
  ) : (
    render()
  );
}

function WithExternalOpen({
  binding,
  children,
}: {
  binding: ExternalOpenBinding;
  children(group: OpenWithGroup): ReactNode;
}) {
  const group = useExternalOpenGroup(binding);
  return children(group);
}

function MediaContent({
  changes,
  onClose,
  onOpenFullPage,
  renderMainHeader,
  target,
  session,
  openWith,
}: SurfaceProps & {
  target: MediaTarget;
  session: ReturnType<typeof useMediaSession>;
  openWith?: OpenWithGroup;
}) {
  const held = target.kind === "held" ? target : null;
  const title =
    target.kind === "held" ? target.name : mediaDisplayName(target.path);
  const openFullPage = onOpenFullPage
    ? async () => {
        await session.prepareFullPageHandoff();
        onOpenFullPage();
      }
    : undefined;
  const remote =
    target.kind !== "held" &&
    ((target.kind === "local" &&
      Boolean(target.sessionSourceKey) &&
      !target.sessionNativeOpen) ||
      isRemoteCopyKey(
        target.kind === "local"
          ? target.sourceScope?.projectPath
          : target.projectPath,
      ));
  // Held media whose data is gone has no way out either.
  const unavailable =
    session.state.phase === "failed" &&
    session.state.failure.kind === "unavailable";
  const renderExternalOpen = (
    presentation: "icon" | "text",
    variant: "default" | "outline" = "outline",
  ) =>
    remote || !openWith ? null : held ? (
      unavailable || !held.action ? null : (
        <HeldMediaActionButton
          action={held.action}
          group={openWith}
          presentation={presentation}
          variant={variant}
        />
      )
    ) : (
      <OpenWithControl
        groups={[openWith]}
        presentation={presentation}
        variant={variant}
      />
    );
  const loadedSource =
    session.state.phase === "loading" || session.state.phase === "ready"
      ? session.state.source
      : null;
  const info = loadedSource ? (
    <MediaMetadataPopover source={loadedSource} />
  ) : undefined;
  const objectActions = info ? (
    <>
      {info}
      {loadedSource?.contentProjectPath && loadedSource.capabilityToken ? (
        <SaveCopyControl
          capabilityToken={loadedSource.capabilityToken}
          filename={title}
        />
      ) : null}
    </>
  ) : undefined;
  const renderTopBar = (viewTools?: ReactNode) =>
    onClose ? (
      <PeekTopBar
        identity={
          <PeekIdentity
            icon={
              <MediaFamilyIcon
                family={
                  loadedSource?.family ??
                  (target.kind === "held"
                    ? target.family
                    : mediaFamilyFromPath(target.path))
                }
              />
            }
            name={title}
          />
        }
        info={objectActions}
        viewTools={viewTools}
        changes={changes}
        openWith={renderExternalOpen("icon")}
        onExpand={openFullPage}
        onClose={onClose}
      />
    ) : (
      renderMainHeader?.({
        objectActions,
        viewTools,
        openWith: remote ? undefined : openWith,
      })
    );

  if (session.state.phase === "loading" || session.state.phase === "ready") {
    const source = session.state.source;
    if (source.family !== "image") {
      return (
        <MediaPlaybackViewer
          key={source.capabilityToken}
          externalOpenError={session.externalOpenError}
          loading={session.state.phase === "loading"}
          onPlaybackError={session.reportPlaybackError}
          onReady={session.markReady}
          onRegisterExternalSuspender={session.registerExternalSuspender}
          onRegisterRendererDisposer={session.registerRendererDisposer}
          onViewStateChange={session.updateViewState}
          source={source}
          renderTopBar={renderTopBar}
          title={title}
          viewState={session.viewState}
        />
      );
    }
    return (
      <MediaImageViewer
        externalOpenError={session.externalOpenError}
        loading={session.state.phase === "loading"}
        onReady={(dimensions) => session.markReady(source, dimensions)}
        onRegisterExternalSuspender={session.registerExternalSuspender}
        onRegisterRendererDisposer={session.registerRendererDisposer}
        onRenderError={() => void session.reportImageError(source)}
        onViewStateChange={session.updateViewState}
        source={source}
        renderTopBar={renderTopBar}
        title={title}
        viewState={session.viewState}
      />
    );
  }

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden">
      {renderTopBar()}
      {session.state.phase === "resolving" ? (
        <MediaLoadingState />
      ) : (
        <MediaFailureState
          failure={session.state.failure}
          viewOnly={!!held && !held.action}
          renderExternalOpen={(variant) => renderExternalOpen("text", variant)}
          onRetry={session.retry}
        />
      )}
      {session.externalOpenError ? (
        <p
          className="shrink-0 border-t px-4 py-2 text-sm text-destructive"
          role="alert"
        >
          {m.media_external_open_error()}
        </p>
      ) : null}
    </div>
  );
}

function mediaFamilyFromPath(path: string) {
  const format = mediaFormatFromPath(path);
  return format ? mediaFamilyFromFormat(format) : "image";
}

function MediaLoadingState() {
  return (
    <div
      className="flex min-h-0 flex-1 flex-col items-center justify-center gap-5 px-8 py-12"
      aria-label={m.media_loading()}
    >
      <div className="flex w-full max-w-md flex-col gap-4">
        <Skeleton className="mx-auto size-12 rounded-xl" />
        <Skeleton className="mx-auto h-5 w-48" />
        <Progress value={15} aria-label={m.media_loading_progress()} />
      </div>
    </div>
  );
}

/**
 * The one way out of Svode of held media, without a choice of applications:
 * "Open in app" or "Open in browser" as its owner names it.
 */
function HeldMediaActionButton({
  action,
  group,
  presentation,
  variant,
}: {
  action: HeldMediaAction;
  group: OpenWithGroup;
  presentation: "icon" | "text";
  variant: "default" | "outline";
}) {
  const Icon = action.kind === "browser" ? Globe : ExternalLink;
  const button = (
    <Button
      type="button"
      variant={variant}
      size={presentation === "text" ? "default" : "icon-sm"}
      aria-label={presentation === "text" ? undefined : action.label}
      disabled={group.pending}
      data-held-media-action={action.kind}
      onClick={() => group.primary.run()}
    >
      <Icon data-icon={presentation === "text" ? "inline-start" : undefined} />
      {presentation === "text" ? action.label : null}
    </Button>
  );
  return presentation === "text" ? (
    button
  ) : (
    <Tooltip>
      <TooltipTrigger asChild>{button}</TooltipTrigger>
      <TooltipContent side="bottom">{action.label}</TooltipContent>
    </Tooltip>
  );
}

function MediaFailureState({
  viewOnly,
  failure,
  renderExternalOpen,
  onRetry,
}: {
  viewOnly: boolean;
  failure: MediaFailure;
  renderExternalOpen(variant: "default" | "outline"): ReactNode;
  onRetry(): void;
}) {
  const externalOnly =
    failure.kind === "external_only" ||
    failure.kind === "unsupported_codec" ||
    failure.kind === "unusable_range";
  return (
    <Empty className="h-full border-0">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <FileWarning />
        </EmptyMedia>
        <EmptyTitle>{mediaFailureTitle(failure)}</EmptyTitle>
        <EmptyDescription>
          {viewOnly && failure.kind === "runtime_error"
            ? m.media_malformed_description()
            : mediaFailureDescription(failure)}
        </EmptyDescription>
      </EmptyHeader>
      {/* Held media whose data is gone: no retry and no way out. */}
      {failure.kind === "unavailable" ? null : (
        <EmptyContent className="flex-row justify-center">
          {externalOnly ? (
            renderExternalOpen("default")
          ) : (
            <Button type="button" onClick={onRetry}>
              <RefreshCw data-icon="inline-start" />
              {m.attachments_retry()}
            </Button>
          )}
          {!externalOnly ? renderExternalOpen("outline") : null}
        </EmptyContent>
      )}
    </Empty>
  );
}
