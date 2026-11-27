import { listenGitCommitted } from "@/platform/git/git-api";
import { listenSpaceDirty } from "@/platform/space/space-api";

type GitWatchUnlistenFn = () => void;
type GitWatchSpaceHandler = (spacePath: string) => void;

export function listenGitWatchDirty(
  spacePath: string,
  handler: GitWatchSpaceHandler,
): Promise<GitWatchUnlistenFn> {
  return listenSpaceDirty((event) => handler(event.payload.space), spacePath);
}

export function listenGitWatchCommitted(
  spacePath: string,
  handler: GitWatchSpaceHandler,
): Promise<GitWatchUnlistenFn> {
  return listenGitCommitted(spacePath, (event) =>
    handler(event.payload.spacePath),
  );
}
