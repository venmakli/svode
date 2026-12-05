import {
  contentSourceUrl,
  issueContentSource,
  revokeContentSource,
  type ContentSourceHandle,
} from "@/platform/content-source/content-source-api";
import { convertFileSrc, invokeCommand } from "@/platform/native/invoke";
import type { ExternalAppDto } from "@/platform/project-openers";

export type MediaFormatDto =
  | "png"
  | "jpeg"
  | "webp"
  | "gif"
  | "svg"
  | "avif"
  | "ico"
  | "mp3"
  | "wav"
  | "m4a"
  | "aac"
  | "flac"
  | "ogg"
  | "opus"
  | "mp4"
  | "m4v"
  | "mov"
  | "webm"
  | "mkv"
  | "avi"
  | "wmv"
  | "mpg"
  | "mpeg"
  | "three_gp"
  | "wma"
  | "aiff";

export interface MediaSourceInputDto {
  projectPath: string;
  spaceId: string | null;
  targetPath: string;
}

export interface MediaSourceSessionDto {
  format: MediaFormatDto;
  family: "image" | "audio" | "video";
  mimeType: string;
  sizeBytes: number;
  generation: string;
  width: number | null;
  height: number | null;
  animated: boolean;
  intrinsicOversized: boolean;
  inlinePreview: boolean;
  requiresRangeRequests: boolean;
  capabilityToken: string;
  contentProjectPath?: string;
  sessionSource?: boolean;
}

export async function createMediaSource(
  input: MediaSourceInputDto,
): Promise<MediaSourceSessionDto & { sourceUrl: string }> {
  return withMediaSourceUrl(
    await issueContentSource<MediaSourceSessionDto>(
      input,
      isImageSourcePath(input.targetPath) ? "image" : "playback",
    ),
  );
}

/** The address the window streams a media capability from. */
export function withMediaSourceUrl(
  source: MediaSourceSessionDto,
): MediaSourceSessionDto & { sourceUrl: string } {
  return {
    ...source,
    sourceUrl: source.contentProjectPath
      ? contentSourceUrl(source as ContentSourceHandle)
      : convertFileSrc(source.capabilityToken, "svode-media"),
  };
}

/** A local file by its absolute path, in or outside the project. */
export async function createLocalMediaSource(
  path: string,
): Promise<MediaSourceSessionDto & { sourceUrl: string }> {
  const source = await invokeCommand<MediaSourceSessionDto>(
    "media_create_local_source",
    { path },
  );
  return {
    ...source,
    sourceUrl: convertFileSrc(source.capabilityToken, "svode-media"),
  };
}

export function revokeMediaSource(
  capabilityToken: string,
  contentProjectPath?: string,
  sessionSource?: boolean,
): Promise<void> {
  if (contentProjectPath)
    return revokeContentSource({ capabilityToken, contentProjectPath, sessionSource });
  return invokeCommand("media_revoke_source", { capabilityToken });
}

export function listMediaExternalApps(
  input: MediaSourceInputDto,
): Promise<ExternalAppDto[]> {
  return invokeCommand<ExternalAppDto[]>("media_list_external_apps", {
    ...input,
  });
}

/** Opens the file in `appId`, or in the OS default application for `null`. */
export function openMediaExternal(
  input: MediaSourceInputDto,
  appId: string | null,
): Promise<void> {
  return invokeCommand("media_open_external", { ...input, appId });
}

export function revealMediaExternal(input: MediaSourceInputDto): Promise<void> {
  return invokeCommand("media_reveal_external", { ...input });
}

/** Applications the OS offers for a local media file by its absolute path. */
export function listLocalMediaExternalApps(
  path: string,
): Promise<ExternalAppDto[]> {
  return invokeCommand<ExternalAppDto[]>("media_local_list_external_apps", {
    path,
  });
}

/** Opens a local media file in `appId`, or in the OS default application for `null`. */
export function openLocalMediaExternal(
  path: string,
  appId: string | null,
): Promise<void> {
  return invokeCommand("media_local_open_external", { path, appId });
}

export function revealLocalMediaExternal(path: string): Promise<void> {
  return invokeCommand("media_local_reveal_external", { path });
}

export function isImageSourcePath(path: string): boolean {
  return /\.(png|jpe?g|webp|gif|svg|avif|ico)$/i.test(path);
}
