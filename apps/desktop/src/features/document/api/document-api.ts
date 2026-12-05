import {
  revokeContentSource,
  type ContentSourceHandle,
} from "@/platform/content-source/content-source-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { listenScopedSignal } from "@/platform/runtime/signals";
import {
  filePreferenceKey,
  type ExternalOpenTarget,
} from "@/features/external-open";
import {
  inspectDocumentSource,
  listDocumentExternalApps,
  openDocumentExternal,
  readDocumentSource,
  revealDocumentExternal,
  validateDocumentSource,
} from "@/platform/document/document-api";

import type {
  DocumentFailure,
  DocumentSourceDescriptor,
  DocumentTarget,
  SpaceDocumentTarget,
} from "../model/types";
import { normalizeRuntimePath } from "../model/types";

export async function loadDocumentDescriptor(
  target: DocumentTarget,
): Promise<DocumentSourceDescriptor> {
  try {
    return target.kind === "local"
      ? await target.inspect()
      : await inspectDocumentSource(toSourceInput(target));
  } catch (error) {
    throw documentFailureFromNative(error);
  }
}

export async function loadDocumentBytes(
  target: DocumentTarget,
  expectedGeneration: string | DocumentSourceDescriptor,
  signal?: AbortSignal,
): Promise<Uint8Array> {
  try {
    const descriptor =
      typeof expectedGeneration === "string" ? undefined : expectedGeneration;
    const handle = sourceHandle(descriptor);
    if (handle) return await readDocumentSource(handle, signal);
    if (target.kind === "local")
      return await target.read(
        typeof expectedGeneration === "string"
          ? expectedGeneration
          : expectedGeneration.generation,
      );
    throw {
      kind: "source_changed",
      message: "Source capability no longer available",
    };
  } catch (error) {
    throw documentFailureFromNative(error);
  }
}

function sourceHandle(
  descriptor?: DocumentSourceDescriptor,
): ContentSourceHandle | null {
  return descriptor?.capabilityToken && descriptor.contentProjectPath
    ? {
        capabilityToken: descriptor.capabilityToken,
        contentProjectPath: descriptor.contentProjectPath,
        ...(descriptor.sessionSource ? { sessionSource: true } : {}),
      }
    : null;
}
export async function releaseDocumentSource(
  descriptor: DocumentSourceDescriptor,
): Promise<void> {
  const handle = sourceHandle(descriptor);
  if (handle) await revokeContentSource(handle).catch(() => undefined);
}
export async function checkDocumentSource(
  target: DocumentTarget,
  descriptor: string | DocumentSourceDescriptor,
) {
  const handle = sourceHandle(
    typeof descriptor === "string" ? undefined : descriptor,
  );
  if (!handle) return;
  try {
    await validateDocumentSource(handle);
  } catch (error) {
    throw documentFailureFromNative(error);
  }
}

/** External open of the Document file; `onAttempt` runs before every launch. */
export function documentExternalOpenTarget(
  target: DocumentTarget,
  onAttempt: () => void,
): ExternalOpenTarget {
  if (target.kind === "local") {
    const { externalOpen } = target;
    return {
      ...externalOpen,
      open: (appId) => {
        onAttempt();
        return externalOpen.open(appId);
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
    listApps: () => listDocumentExternalApps(input),
    open: (appId) => {
      onAttempt();
      return openDocumentExternal(input, appId);
    },
    reveal: () => {
      onAttempt();
      return revealDocumentExternal(input);
    },
  };
}

export function subscribeDocumentInvalidated(
  target: DocumentTarget,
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

export function documentFailureFromNative(error: unknown): DocumentFailure {
  if (isNativeDocumentError(error)) {
    switch (error.kind) {
      case "resource_limit":
        return {
          actualBytes: error.actualBytes,
          detail: error.message,
          kind: "resource_limit",
          limitBytes: error.limitBytes,
        };
      case "source_changed":
        return { kind: "source_changed" };
      case "source_missing":
        return { kind: "source_missing" };
      case "external_open_failed":
        return { detail: error.message, kind: "renderer_error" };
      case "source_inaccessible":
      case "unsupported_format":
        return { detail: error.message, kind: "external_only" };
    }
  }
  return {
    detail: error instanceof Error ? error.message : String(error),
    kind: "renderer_error",
  };
}

function toSourceInput(target: SpaceDocumentTarget) {
  return {
    projectPath: target.projectPath,
    spaceId: target.spaceId,
    targetPath: target.path,
  };
}

function normalizeRelativePath(value: string) {
  return value.replaceAll("\\", "/").replace(/^\.\//u, "");
}

function isNativeDocumentError(value: unknown): value is {
  kind:
    | "source_missing"
    | "source_inaccessible"
    | "unsupported_format"
    | "resource_limit"
    | "source_changed"
    | "external_open_failed";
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
