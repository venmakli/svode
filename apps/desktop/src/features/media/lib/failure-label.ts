import * as m from "@/paraglide/messages.js";
import type { MediaFailure } from "../model/types";

export function mediaFailureTitle(failure: MediaFailure) {
  switch (failure.kind) {
    case "unavailable":
      return m.media_unavailable_title();
    case "external_only":
      return m.media_external_only_title();
    case "malformed":
      return m.media_malformed_title();
    case "unsupported_codec":
      return m.media_unsupported_codec_title();
    case "unusable_range":
      return m.media_unusable_range_title();
    case "playback_error":
      return m.media_playback_error_title();
    case "resource_limit":
      return m.media_resource_limit_title();
    case "source_changed":
      return m.media_source_changed_title();
    case "source_missing":
      return m.media_source_missing_title();
    case "source_unavailable":
      return m.media_source_unavailable_title();
    case "capability_unavailable":
      return m.runtime_error_remote_surface_unavailable();
    case "runtime_error":
      return m.media_runtime_error_title();
  }
}

export function mediaFailureDescription(failure: MediaFailure) {
  switch (failure.kind) {
    case "unavailable":
      return failure.detail ?? "";
    case "external_only":
      return m.media_external_only_description();
    case "malformed":
      return m.media_malformed_description();
    case "unsupported_codec":
      return m.media_unsupported_codec_description();
    case "unusable_range":
      return m.media_unusable_range_description();
    case "playback_error":
      return m.media_playback_error_description();
    case "resource_limit":
      return m.media_resource_limit_description();
    case "source_changed":
      return m.media_source_changed_description();
    case "source_missing":
      return m.media_source_missing_description();
    case "source_unavailable":
      return m.media_source_unavailable_description();
    case "capability_unavailable":
      return failure.detail ?? m.runtime_error_remote_surface_update_host();
    case "runtime_error":
      return m.media_runtime_error_description();
  }
}
