import { RASTER_SIDE_LIMIT, RASTER_PIXEL_LIMIT } from "../model/image-limits";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent,
  type ReactNode,
} from "react";
import { Expand, Minus, Pause, Play, Plus, RefreshCw } from "lucide-react";

import { Button } from "@/components/ui/button";
import { ButtonGroup, ButtonGroupText } from "@/components/ui/button-group";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import * as m from "@/paraglide/messages.js";
import { cn } from "@/shared/lib/utils";

import type { MediaSourceDescriptor, MediaViewState } from "../model/types";

const MIN_ZOOM = 0.05;
const MAX_ZOOM = 4;
const PAN_STEP = 48;

const transparencyBackground: CSSProperties = {
  backgroundColor: "var(--background)",
  backgroundImage:
    "linear-gradient(45deg,color-mix(in oklab,var(--muted) 70%,transparent) 25%,transparent 25%),linear-gradient(-45deg,color-mix(in oklab,var(--muted) 70%,transparent) 25%,transparent 25%),linear-gradient(45deg,transparent 75%,color-mix(in oklab,var(--muted) 70%,transparent) 75%),linear-gradient(-45deg,transparent 75%,color-mix(in oklab,var(--muted) 70%,transparent) 75%)",
  backgroundPosition: "0 0,0 8px,8px -8px,-8px 0",
  backgroundSize: "16px 16px",
};

export function MediaImageViewer({
  externalOpenError,
  loading,
  onReady,
  onRegisterExternalSuspender,
  onRegisterRendererDisposer,
  onRenderError,
  onViewStateChange,
  source,
  title,
  renderTopBar,
  viewState,
}: {
  externalOpenError: boolean;
  loading: boolean;
  onReady(dimensions: { width: number; height: number }): void;
  onRegisterExternalSuspender(suspender: () => void): () => void;
  onRegisterRendererDisposer(disposer: () => void): () => void;
  onRenderError(): void;
  onViewStateChange(
    update: MediaViewState | ((current: MediaViewState) => MediaViewState),
  ): void;
  source: MediaSourceDescriptor;
  title: string;
  renderTopBar(viewTools?: ReactNode): ReactNode;
  viewState: MediaViewState;
}) {
  const viewportRef = useRef<HTMLDivElement>(null);
  const imageRef = useRef<HTMLImageElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const dragRef = useRef<{
    pointerId: number;
    startX: number;
    startY: number;
    scrollLeft: number;
    scrollTop: number;
  } | null>(null);
  const restoredSourceRef = useRef<string | null>(null);
  const [viewportSize, setViewportSize] = useState({ height: 0, width: 0 });
  const [runtimeDimensions, setRuntimeDimensions] = useState<{
    height: number;
    width: number;
  } | null>(null);
  const [dragging, setDragging] = useState(false);
  const [gifPlaying, setGifPlaying] = useState(false);
  const [gifUrl, setGifUrl] = useState(
    source.animated ? source.sourceUrl : null,
  );
  const [gifNonce, setGifNonce] = useState(0);
  const dimensions = useMemo(
    () =>
      source.width && source.height
        ? { height: source.height, width: source.width }
        : runtimeDimensions,
    [runtimeDimensions, source.height, source.width],
  );
  const maximumZoom = maxSafeZoom(source);
  const allowSmallFit =
    source.snapshot && viewportSize.width > 32 && viewportSize.height > 32;
  const floor = allowSmallFit ? 0 : MIN_ZOOM;
  const fitScale = dimensions
    ? Math.min(
        1,
        source.snapshot ? maximumZoom : MAX_ZOOM,
        Math.max(floor, (viewportSize.width - 32) / dimensions.width),
        Math.max(floor, (viewportSize.height - 32) / dimensions.height),
      )
    : 1;
  const scale = viewState.mode === "fit" ? fitScale : viewState.zoom;
  const renderedWidth = dimensions ? dimensions.width * scale : undefined;
  const renderedHeight = dimensions ? dimensions.height * scale : undefined;
  const minimumZoom = source.snapshot
    ? Math.min(MIN_ZOOM, fitScale, scale)
    : MIN_ZOOM;
  const canUseActualSize = maximumZoom >= 1;
  const canPan =
    Boolean(renderedWidth && renderedWidth > viewportSize.width - 24) ||
    Boolean(renderedHeight && renderedHeight > viewportSize.height - 24);

  useEffect(() => {
    const viewport = viewportRef.current;
    if (!viewport) return;
    const update = () =>
      setViewportSize({
        height: viewport.clientHeight,
        width: viewport.clientWidth,
      });
    update();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(update);
    observer.observe(viewport);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const viewport = viewportRef.current;
    if (
      !viewport ||
      !renderedWidth ||
      !renderedHeight ||
      restoredSourceRef.current === source.capabilityToken
    ) {
      return;
    }
    viewport.scrollTo({ left: viewState.panX, top: viewState.panY });
    restoredSourceRef.current = source.capabilityToken;
  }, [
    renderedHeight,
    renderedWidth,
    source.capabilityToken,
    viewState.panX,
    viewState.panY,
  ]);

  const freezeGif = useCallback(() => {
    if (!source.animated) return;
    const image = imageRef.current;
    const canvas = canvasRef.current;
    if (
      image?.complete &&
      canvas &&
      image.naturalWidth &&
      image.naturalHeight
    ) {
      canvas.width = image.naturalWidth;
      canvas.height = image.naturalHeight;
      const context = canvas.getContext("2d");
      context?.drawImage(image, 0, 0);
    }
    image?.removeAttribute("src");
    setGifUrl(null);
    setGifPlaying(false);
  }, [source.animated]);

  useEffect(
    () =>
      onRegisterRendererDisposer(() => {
        imageRef.current?.removeAttribute("src");
        const canvas = canvasRef.current;
        if (canvas) {
          canvas.width = 0;
          canvas.height = 0;
        }
      }),
    [onRegisterRendererDisposer],
  );

  useEffect(
    () => onRegisterExternalSuspender(freezeGif),
    [freezeGif, onRegisterExternalSuspender],
  );

  const handleImageLoad = useCallback(() => {
    const image = imageRef.current;
    if (!image?.naturalWidth || !image.naturalHeight) {
      onRenderError();
      return;
    }
    // WebViews may constrain decoded image dimensions. Keep the original SVG
    // measurements and the safety bounds derived from them.
    const loadedDimensions =
      source.snapshot && source.width && source.height
        ? { width: source.width, height: source.height }
        : {
            height: image.naturalHeight,
            width: image.naturalWidth,
          };
    setRuntimeDimensions(loadedDimensions);
    onReady(loadedDimensions);
    if (source.animated && !gifPlaying) {
      try {
        freezeGif();
      } catch {
        onRenderError();
      }
    }
  }, [
    freezeGif,
    gifPlaying,
    onReady,
    onRenderError,
    source.animated,
    source.snapshot,
    source.width,
    source.height,
  ]);

  const setZoom = (zoom: number) => {
    const bounded = Math.min(maximumZoom, Math.max(minimumZoom, zoom));
    onViewStateChange((current) => ({
      ...current,
      mode: "custom",
      zoom: bounded,
    }));
  };
  const setFit = () =>
    onViewStateChange((current) => ({
      ...current,
      mode: "fit",
      panX: 0,
      panY: 0,
    }));
  const playGif = () => {
    const nonce = gifNonce + 1;
    setGifNonce(nonce);
    setGifPlaying(true);
    setGifUrl(`${source.sourceUrl}?play=${nonce}`);
  };
  const replayGif = () => {
    const nonce = gifNonce + 1;
    setGifNonce(nonce);
    setGifPlaying(true);
    setGifUrl(`${source.sourceUrl}?replay=${nonce}`);
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const viewport = viewportRef.current;
    if (!viewport) return;
    if (event.key === "+" || event.key === "=") {
      event.preventDefault();
      setZoom(scale * 1.25);
    } else if (event.key === "-") {
      event.preventDefault();
      setZoom(scale / 1.25);
    } else if (event.key === "0") {
      event.preventDefault();
      setFit();
    } else if (event.key === "1" && canUseActualSize) {
      event.preventDefault();
      setZoom(1);
    } else if (event.key === " " && source.animated) {
      event.preventDefault();
      if (gifPlaying) freezeGif();
      else playGif();
    } else if (event.key === "ArrowLeft" && canPan) {
      event.preventDefault();
      viewport.scrollBy({ left: -PAN_STEP });
    } else if (event.key === "ArrowRight" && canPan) {
      event.preventDefault();
      viewport.scrollBy({ left: PAN_STEP });
    } else if (event.key === "ArrowUp" && canPan) {
      event.preventDefault();
      viewport.scrollBy({ top: -PAN_STEP });
    } else if (event.key === "ArrowDown" && canPan) {
      event.preventDefault();
      viewport.scrollBy({ top: PAN_STEP });
    }
  };

  const startPan = (event: PointerEvent<HTMLDivElement>) => {
    const viewport = viewportRef.current;
    if (!viewport || !canPan || event.button !== 0) return;
    viewport.focus();
    viewport.setPointerCapture(event.pointerId);
    dragRef.current = {
      pointerId: event.pointerId,
      scrollLeft: viewport.scrollLeft,
      scrollTop: viewport.scrollTop,
      startX: event.clientX,
      startY: event.clientY,
    };
    setDragging(true);
  };
  const movePan = (event: PointerEvent<HTMLDivElement>) => {
    const viewport = viewportRef.current;
    const drag = dragRef.current;
    if (!viewport || !drag || drag.pointerId !== event.pointerId) return;
    viewport.scrollLeft = drag.scrollLeft - (event.clientX - drag.startX);
    viewport.scrollTop = drag.scrollTop - (event.clientY - drag.startY);
  };
  const endPan = (event: PointerEvent<HTMLDivElement>) => {
    const viewport = viewportRef.current;
    if (!viewport || dragRef.current?.pointerId !== event.pointerId) return;
    dragRef.current = null;
    setDragging(false);
    if (viewport.hasPointerCapture(event.pointerId)) {
      viewport.releasePointerCapture(event.pointerId);
    }
    onViewStateChange((current) => ({
      ...current,
      panX: viewport.scrollLeft,
      panY: viewport.scrollTop,
    }));
  };

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden">
      {renderTopBar(
        <MediaImageToolbar
          canUseActualSize={canUseActualSize}
          gifPlaying={gifPlaying}
          onFit={setFit}
          onGifPause={freezeGif}
          onGifPlay={playGif}
          onGifReplay={replayGif}
          onZoomIn={() => setZoom(scale * 1.25)}
          onZoomOut={() => setZoom(scale / 1.25)}
          onZoomOne={() => setZoom(1)}
          scale={scale}
          source={source}
        />,
      )}
      <div
        ref={viewportRef}
        className={cn(
          "relative min-h-0 flex-1 overflow-auto outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
          canPan && (dragging ? "cursor-grabbing" : "cursor-grab"),
        )}
        style={transparencyBackground}
        tabIndex={0}
        aria-label={m.media_image_viewport()}
        aria-busy={loading}
        onKeyDown={handleKeyDown}
        onPointerCancel={endPan}
        onPointerDown={startPan}
        onPointerMove={movePan}
        onPointerUp={endPan}
        onScroll={(event) => {
          if (dragRef.current) return;
          onViewStateChange((current) => ({
            ...current,
            panX: event.currentTarget.scrollLeft,
            panY: event.currentTarget.scrollTop,
          }));
        }}
      >
        <div className="flex min-h-full min-w-full p-4">
          {source.animated ? (
            <>
              <canvas
                ref={canvasRef}
                className={cn("m-auto shrink-0", gifPlaying && "hidden")}
                style={{ height: renderedHeight, width: renderedWidth }}
                aria-hidden={gifPlaying}
                aria-label={title}
                role="img"
              />
              <img
                ref={imageRef}
                alt={gifPlaying ? title : ""}
                aria-hidden={!gifPlaying}
                className={cn("m-auto shrink-0", !gifPlaying && "hidden")}
                crossOrigin="anonymous"
                draggable={false}
                src={gifUrl ?? undefined}
                style={{ height: renderedHeight, width: renderedWidth }}
                onError={onRenderError}
                onLoad={handleImageLoad}
              />
            </>
          ) : (
            <img
              ref={imageRef}
              alt={title}
              className={cn("m-auto shrink-0", source.snapshot && "max-w-none")}
              crossOrigin={source.remote ? undefined : "anonymous"}
              referrerPolicy={source.remote ? "no-referrer" : undefined}
              draggable={false}
              src={source.sourceUrl}
              style={{ height: renderedHeight, width: renderedWidth }}
              onError={onRenderError}
              onLoad={handleImageLoad}
            />
          )}
        </div>
        {loading ? (
          <div className="absolute inset-0 flex items-center justify-center bg-background/70">
            <Skeleton className="size-16 rounded-xl" />
          </div>
        ) : null}
      </div>
      {externalOpenError ? (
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

function MediaImageToolbar({
  canUseActualSize,
  gifPlaying,
  onFit,
  onGifPause,
  onGifPlay,
  onGifReplay,
  onZoomIn,
  onZoomOne,
  onZoomOut,
  scale,
  source,
}: {
  canUseActualSize: boolean;
  gifPlaying: boolean;
  onFit(): void;
  onGifPause(): void;
  onGifPlay(): void;
  onGifReplay(): void;
  onZoomIn(): void;
  onZoomOne(): void;
  onZoomOut(): void;
  scale: number;
  source: MediaSourceDescriptor;
}) {
  return (
    <>
      {source.animated ? (
        <ButtonGroup aria-label={m.media_animation_controls()}>
          <ToolbarButton
            grouped
            label={gifPlaying ? m.media_pause() : m.media_play()}
            onClick={gifPlaying ? onGifPause : onGifPlay}
          >
            {gifPlaying ? <Pause /> : <Play />}
          </ToolbarButton>
          <ToolbarButton grouped label={m.media_replay()} onClick={onGifReplay}>
            <RefreshCw />
          </ToolbarButton>
        </ButtonGroup>
      ) : null}
      <ButtonGroup aria-label={m.media_zoom_controls()}>
        <ToolbarButton grouped label={m.media_zoom_out()} onClick={onZoomOut}>
          <Minus />
        </ToolbarButton>
        <ButtonGroupText className="h-7 min-w-12 justify-center rounded-none px-2 text-xs font-normal tabular-nums">
          {Math.round(scale * 100)}%
        </ButtonGroupText>
        <ToolbarButton grouped label={m.media_zoom_in()} onClick={onZoomIn}>
          <Plus />
        </ToolbarButton>
      </ButtonGroup>
      <ButtonGroup aria-label={m.media_size_controls()}>
        <ToolbarButton grouped label={m.media_fit()} onClick={onFit}>
          <Expand />
        </ToolbarButton>
        <ToolbarButton
          disabled={!canUseActualSize}
          grouped
          label={m.media_actual_size()}
          onClick={onZoomOne}
        >
          <span className="text-[11px] font-semibold">1:1</span>
        </ToolbarButton>
      </ButtonGroup>
    </>
  );
}

function ToolbarButton({
  children,
  disabled,
  grouped = false,
  label,
  onClick,
}: {
  children: ReactNode;
  disabled?: boolean;
  grouped?: boolean;
  label: string;
  onClick(): void;
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type="button"
          disabled={disabled}
          size="icon-sm"
          variant={grouped ? "outline" : "ghost"}
          aria-label={label}
          onClick={onClick}
        >
          {children}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

export function maxSafeZoom(source: MediaSourceDescriptor) {
  if (!source.intrinsicOversized || !source.width || !source.height) {
    return MAX_ZOOM;
  }
  return Math.max(
    source.snapshot ? 0 : MIN_ZOOM,
    Math.min(
      RASTER_SIDE_LIMIT / source.width,
      RASTER_SIDE_LIMIT / source.height,
      Math.sqrt(RASTER_PIXEL_LIMIT / (source.width * source.height)),
    ),
  );
}
