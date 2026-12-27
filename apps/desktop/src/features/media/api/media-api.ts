import { RASTER_SIDE_LIMIT, RASTER_PIXEL_LIMIT } from "../model/image-limits";
import { validateContentSource } from "@/platform/content-source/content-source-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listenScopedSignal } from "@/platform/runtime/signals";
import {
  filePreferenceKey,
  type ExternalOpenTarget,
} from "@/features/external-open";
import {
  createMediaSource,
  listMediaExternalApps,
  openMediaExternal,
  revealMediaExternal,
  revokeMediaSource,
  withMediaSourceUrl,
} from "@/platform/media/media-api";

import type {
  HeldMedia,
  MediaFailure,
  MediaSourceDescriptor,
  MediaTarget,
  SpaceMediaTarget,
} from "../model/types";
import { mediaFormatFromMime, normalizeRuntimePath } from "../model/types";

/** A source the viewer shows, and how to let it go once it closes. */
export interface LoadedMediaSource {
  source: MediaSourceDescriptor;
  release(): Promise<void>;
}

let nextHeldSource = 1;

export async function loadMediaSource(
  target: MediaTarget,
): Promise<LoadedMediaSource> {
  if (target.kind === "held") return loadHeldMedia(target);
  let source: MediaSourceDescriptor;
  try {
    source =
      target.kind === "local"
        ? withMediaSourceUrl(await target.createSource())
        : await createMediaSource(toSourceInput(target));
  } catch (error) {
    throw mediaFailureFromNative(error);
  }
  return {
    source,
    release: () =>
      revokeMediaSource(
        source.capabilityToken,
        source.contentProjectPath,
        source.sessionSource,
      ).catch(() => undefined),
  };
}

async function loadHeldMedia(target: HeldMedia): Promise<LoadedMediaSource> {
  const content = await target.load();
  if ("unavailable" in content) {
    throw {
      detail: content.unavailable,
      kind: "unavailable",
    } satisfies MediaFailure;
  }
  const dimensions = content.snapshot;
  return {
    source: {
      animated: false,
      capabilityToken: `held:${nextHeldSource++}`,
      family: target.family,
      format: content.mimeType ? mediaFormatFromMime(content.mimeType) : null,
      generation: "",
      height: dimensions?.height ?? null,
      inlinePreview: true,
      snapshot: !!dimensions,
      intrinsicOversized:
        !!dimensions &&
        (dimensions.width > RASTER_SIDE_LIMIT ||
          dimensions.height > RASTER_SIDE_LIMIT ||
          dimensions.width * dimensions.height > RASTER_PIXEL_LIMIT),
      mimeType: content.mimeType ?? "",
      remote: content.remote,
      requiresRangeRequests: false,
      sizeBytes: content.sizeBytes,
      sourceUrl: content.url,
      width: dimensions?.width ?? null,
    },
    release: async () => content.release?.(),
  };
}

export async function checkMediaSource(
  target: MediaTarget,
  source?: MediaSourceDescriptor,
) {
  if (source?.contentProjectPath) {
    try {
      await validateContentSource({
        contentProjectPath: source.contentProjectPath,
        capabilityToken: source.capabilityToken,
        sessionSource: source.sessionSource,
      });
      return;
    } catch (error) {
      throw mediaFailureFromNative(error);
    }
  }
  // The absolute local carve-out has no registered Space; held media no
  // file. Every ordinary project/Skill source must carry its issued handle.
  if (target.kind === "local" || target.kind === "held") return;
  throw { kind: "source_unavailable" } satisfies MediaFailure;
}

/**
 * External open of the Media file. `beforeOpen` runs before every launch in an
 * application (playback pauses there); `onAttempt` before every action.
 */
export function mediaExternalOpenTarget(
  target: MediaTarget,
  { beforeOpen, onAttempt }: { beforeOpen(): Promise<void>; onAttempt(): void },
): ExternalOpenTarget | null {
  if (target.kind === "held") {
    const { action } = target;
    if (!action) return null;
    // One action without a choice of applications or a file to reveal.
    return {
      preferenceKey: `held:${action.kind}`,
      listApps: async () => [],
      open: async () => {
        onAttempt();
        await beforeOpen();
        await action.run();
      },
    };
  }
  if (target.kind === "local") {
    const { externalOpen } = target;
    return {
      ...externalOpen,
      open: async (appId) => {
        onAttempt();
        await beforeOpen();
        await externalOpen.open(appId);
      },
      ...(externalOpen.reveal
        ? {
            reveal: async () => {
              onAttempt();
              await externalOpen.reveal?.();
            },
          }
        : {}),
    };
  }
  if (isRemoteCopyKey(target.projectPath))
    return {
      preferenceKey: filePreferenceKey(target.path),
      listApps: async () => [],
      open: async () => {
        throw new Error("Remote source is not a local file");
      },
    };
  const input = toSourceInput(target);
  return {
    preferenceKey: filePreferenceKey(target.path),
    listApps: () => listMediaExternalApps(input),
    open: async (appId) => {
      onAttempt();
      await beforeOpen();
      await openMediaExternal(input, appId);
    },
    reveal: () => {
      onAttempt();
      return revealMediaExternal(input);
    },
  };
}

export function subscribeMediaInvalidated(
  target: MediaTarget,
  handler: (refresh?: boolean) => void,
): Promise<() => void> {
  if (target.kind === "local" && target.sessionSourceKey) {
    // A session source need not be under a watched Space. Revalidate its
    // admitted token; never retarget an old viewer to another copy.
    const timer = setInterval(() => handler(), 1500);
    return Promise.resolve(() => clearInterval(timer));
  }
  if (target.kind === "local" && target.sourceScope) {
    const { projectPath, spacePath } = target.sourceScope;
    return listenScopedSignal(
      { kind: "space", project: projectPath, space: spacePath },
      (signal) => {
        if (
          signal.name === "runtime:refresh" &&
          signal.payload.projectPath === projectPath
        )
          handler(true);
        if (
          signal.name === "agent-context:changed" &&
          signal.payload.projectPath === projectPath &&
          signal.payload.spacePath === spacePath
        )
          handler();
      },
    );
  }
  if (target.kind !== undefined) return Promise.resolve(() => undefined);
  return listenScopedSignal(
    { kind: "space", project: target.projectPath, space: target.spacePath },
    (signal) => {
      if (
        signal.name === "runtime:refresh" &&
        signal.payload.projectPath === target.projectPath
      ) {
        handler(true);
        return;
      }
      if (signal.name !== "attachments:invalidated") return;
      const event = signal.payload;
      if (
        normalizeRuntimePath(event.projectPath) !==
          normalizeRuntimePath(target.projectPath) ||
        normalizeRuntimePath(event.spacePath) !==
          normalizeRuntimePath(target.spacePath)
      ) {
        return;
      }
      if (
        event.changes.some(
          (change) =>
            change.kind === "boundary" ||
            (change.kind === "binary" &&
              normalizeRelativePath(change.path) ===
                normalizeRelativePath(target.path)),
        )
      ) {
        handler();
      }
    },
  );
}

export function mediaFailureFromNative(error: unknown): MediaFailure {
  if (isNativeMediaError(error)) {
    switch (error.kind) {
      case "resource_limit":
        return {
          actualBytes: error.actualBytes,
          detail: error.message,
          kind: "resource_limit",
          limitBytes: error.limitBytes,
        };
      case "unusable_range":
        return { detail: error.message, kind: "unusable_range" };
      case "malformed":
        return { detail: error.message, kind: "malformed" };
      case "source_changed":
        return { kind: "source_changed" };
      case "source_missing":
        return { kind: "source_missing" };
      case "capability_unavailable":
        return { detail: error.message, kind: "capability_unavailable" };
      case "source_unavailable":
        return { detail: error.message, kind: "source_unavailable" };
      case "unsupported_format":
        return { detail: error.message, kind: "external_only" };
      case "external_open_failed":
        return { detail: error.message, kind: "runtime_error" };
    }
  }
  return {
    detail: error instanceof Error ? error.message : String(error),
    kind: "runtime_error",
  };
}

function toSourceInput(target: SpaceMediaTarget) {
  return {
    projectPath: target.projectPath,
    spaceId: target.spaceId,
    targetPath: target.path,
  };
}

function normalizeRelativePath(value: string) {
  return value.replaceAll("\\", "/").replace(/^\.\//u, "");
}

function isNativeMediaError(value: unknown): value is {
  kind:
    | "source_missing"
    | "capability_unavailable"
    | "source_unavailable"
    | "unsupported_format"
    | "resource_limit"
    | "malformed"
    | "source_changed"
    | "external_open_failed"
    | "unusable_range";
  message: string;
  limitBytes?: number;
  actualBytes?: number;
} {
  return (
    typeof value === "object" &&
    value !== null &&
    "kind" in value &&
    typeof value.kind === "string" &&
    "message" in value &&
    typeof value.message === "string"
  );
}
