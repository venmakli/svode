import { checkGitAvailability } from "@/platform/git/git-api";
import { retryLocalHomeRuntime } from "@/platform/runtime/client";
import type { GitAvailability } from "../model";
import { toGitAvailability } from "./git-mappers";

export function getGitAvailability(): Promise<GitAvailability> {
  return checkGitAvailability().then(toGitAvailability);
}

export function retryGitHostConnection(): Promise<void> {
  return retryLocalHomeRuntime();
}
