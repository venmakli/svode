import { useSyncExternalStore } from "react";
import {
  isContentQuitHeld,
  subscribeContentQuitHold,
} from "../model/active-surface-deactivation";

export function useContentQuitHeld() {
  return useSyncExternalStore(subscribeContentQuitHold, isContentQuitHeld);
}
