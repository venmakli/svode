import type { MediaFailure } from "./types";

export function classifyPlaybackFailure(
  mediaErrorCode: number,
  metadataLoaded: boolean,
  requiresRangeRequests: boolean,
): MediaFailure {
  if (mediaErrorCode === 4) return { kind: "unsupported_codec" };
  if (!metadataLoaded && mediaErrorCode === 3) return { kind: "malformed" };
  if (!metadataLoaded && mediaErrorCode === 2 && requiresRangeRequests) {
    return { kind: "unusable_range" };
  }
  return { kind: "playback_error" };
}
