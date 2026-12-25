import { convertFileSrc, invokeCommand } from "@/platform/native/invoke";
import {
  invokeRuntime,
  invokeSessionContent,
  RuntimeCapabilityUnavailableError,
  RemoteRuntimeActionError,
} from "@/platform/runtime/client";
import * as m from "@/paraglide/messages.js";

export interface ContentSourceAddress {
  projectPath: string;
  spaceId: string | null;
  targetPath: string;
}
export interface ContentSourceHandle {
  capabilityToken: string;
  contentProjectPath: string;
  sourceSpacePath?: string;
  sourcePath?: string;
  sessionSource?: boolean;
  nativeOpen?: boolean;
}
export type SessionFileSelector =
  | { kind: "user_link"; uri: string }
  | { kind: "tool_location"; path: string }
  | { kind: "media"; path: string; segmentId: string }
  | { kind: "text"; literal: string; syntax: "link" | "image" | "inline_code" };

export type SessionSourceReference =
  | {
      kind: "activity";
      item: { itemId: string; assignment?: string; selector: SessionFileSelector };
    }
  | { kind: "custody"; reference: string };

export interface SessionSourceIntent {
  projectPath: string;
  session: { agent: string; namespace: "native" | "acp"; sessionId: string };
  reference: SessionSourceReference;
  lease?: string;
  expectedParticipant?: string;
}

/** A turn row's exact source metadata, without issuing any byte capability. */
export function sessionHtmlPreview(
  intent: SessionSourceIntent,
): Promise<boolean> {
  return invokeSessionContent<boolean>({
    type: "session_content_html_preview",
    ...intent,
  });
}

/** Native open of the observed item does not require a previewable format. */
export function openObservedSessionFile(
  intent: SessionSourceIntent,
): Promise<void> {
  return invokeSessionContent({
    type: "session_content_native_open",
    ...intent,
  });
}

export async function issueSessionContentSource<T>(
  intent: SessionSourceIntent,
): Promise<T & ContentSourceHandle & { displayName: string }> {
  try {
    const source = await invokeSessionContent<
      T & ContentSourceHandle & { displayName: string }
    >({
      type: "session_content_issue",
      ...intent,
    });
    return {
      ...source,
      contentProjectPath: intent.projectPath,
      sessionSource: true,
    };
  } catch (error) {
    const cause =
      error instanceof RemoteRuntimeActionError ? error.cause : error;
    const category =
      typeof cause === "object" && cause !== null && "class" in cause
        ? cause.class
        : undefined;
    if (
      error instanceof RuntimeCapabilityUnavailableError ||
      category === "invalid_parameters" ||
      category === "capability_unavailable" ||
      category === "remote_capability_unavailable" ||
      category === "incompatible_runtime"
    ) {
      throw {
        kind: "capability_unavailable",
        message: m.runtime_error_remote_surface_update_host(),
      };
    }
    throw sourceError(error);
  }
}

export type ContentSourceKind =
  | "document"
  | "image"
  | "asset"
  | "skill_document"
  | "skill_image"
  | "playback"
  | "playback_asset"
  | "skill_playback";

function sourceError(error: unknown): unknown {
  if (typeof error !== "object" || error === null) return error;
  // Direct URI delivery returns the Rust wire envelope; runtime IPC has
  // already decoded it. Both carry the same content-source evidence.
  const category =
    "class" in error ? error.class : "kind" in error ? error.kind : undefined;
  if (
    category === "operation" &&
    "code" in error &&
    error.code === "content_source" &&
    "evidence" in error
  )
    return error.evidence;
  if (category === "address_denied" || category === "runtime_restarted")
    return { kind: "source_changed", message: "Source no longer available" };
  return error;
}
export async function issueContentSource<T>(
  address: ContentSourceAddress,
  kind: ContentSourceKind,
  options: { itemId?: string; documentPath?: string } = {},
): Promise<T & ContentSourceHandle> {
  try {
    const facts = await invokeRuntime<
      T & {
        capabilityToken: string;
        sourceSpaceRelative?: string;
        sourceSpacePath?: string;
        sourcePath?: string;
      }
    >("content_source_issue", { ...address, kind, ...options });
    const sourceSpacePath =
      facts.sourceSpacePath ??
      (typeof facts.sourceSpaceRelative !== "string"
        ? undefined
        : facts.sourceSpaceRelative === "."
          ? address.projectPath
          : `${address.projectPath.replace(/\/$/, "")}/${facts.sourceSpaceRelative}`);
    return {
      ...facts,
      contentProjectPath: address.projectPath,
      sourceSpacePath,
    };
  } catch (error) {
    // Prior peers support ordinary ContentSource, but cannot issue the new
    // playback intent. No range query or native fallback is attempted.
    if (["playback", "playback_asset", "skill_playback"].includes(kind)) {
      const cause =
        error instanceof RemoteRuntimeActionError ? error.cause : error;
      const category =
        typeof cause === "object" && cause !== null && "class" in cause
          ? cause.class
          : undefined;
      if (
        error instanceof RuntimeCapabilityUnavailableError ||
        category === "invalid_parameters" ||
        category === "capability_unavailable" ||
        category === "remote_capability_unavailable" ||
        category === "incompatible_runtime"
      ) {
        throw {
          kind: "capability_unavailable",
          message:
            error instanceof Error
              ? error.message
              : m.runtime_error_remote_surface_update_host(),
        };
      }
    }
    throw sourceError(error);
  }
}
export function contentSourceUrl(handle: ContentSourceHandle): string {
  return convertFileSrc(handle.capabilityToken, "svode-content");
}
export async function readContentSource(
  handle: ContentSourceHandle,
  signal?: AbortSignal,
): Promise<Uint8Array> {
  const reply = await fetch(contentSourceUrl(handle), {
    signal,
    cache: "no-store",
  });
  if (!reply.ok) {
    const error: unknown = await reply.json().catch(() => null);
    throw sourceError(
      error ?? {
        kind: "source_changed",
        message: "Source no longer available",
      },
    );
  }
  return new Uint8Array(await reply.arrayBuffer());
}
export async function validateContentSource(
  handle: ContentSourceHandle,
): Promise<void> {
  try {
    if (handle.sessionSource) {
      await invokeSessionContent({
        type: "session_content_validate",
        capabilityToken: handle.capabilityToken,
      });
      return;
    }
    await invokeRuntime("content_source_validate", {
      projectPath: handle.contentProjectPath,
      capabilityToken: handle.capabilityToken,
    });
  } catch (error) {
    throw sourceError(error);
  }
}
export function revokeContentSource(
  handle: ContentSourceHandle,
): Promise<void> {
  if (handle.sessionSource)
    return invokeSessionContent({
      type: "session_content_revoke",
      capabilityToken: handle.capabilityToken,
    });
  return invokeRuntime("content_source_revoke", {
    projectPath: handle.contentProjectPath,
    capabilityToken: handle.capabilityToken,
  });
}

export function openEmbeddedAssetExternal(input: {
  projectPath: string;
  spaceId: string | null;
  documentPath: string;
  assetPath: string;
}): Promise<void> {
  return invokeCommand("open_asset_external", input);
}

/** The device OS effect uses an exact already-issued same-machine session source. */
export function sessionNativeExternal<T>(
  capabilityToken: string,
  action:
    | { kind: "list" }
    | { kind: "open"; appId: string | null }
    | { kind: "reveal" },
): Promise<T> {
  return invokeCommand<T>("session_native_external", {
    capabilityToken,
    action,
  });
}
