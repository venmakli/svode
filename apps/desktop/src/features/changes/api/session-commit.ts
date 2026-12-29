import { useGitStore } from "@/features/git";
import {
  commitPathsAndMaybeSync,
  explicitCommitRefusal,
  type GitCommitRefusal,
} from "@/features/git/editor";
import type { ChangesTarget } from "../model/scope";
import {
  captureChangesStatus,
  sessionArea,
  sessionAreaParts,
} from "../model/session-scope";

/**
 * Commit the uncommitted work of a chat session (Stage 11 1.7): only the
 * paths of its area, Space by Space; the backend splits each into version
 * groups. A Page holding a source conflict in one of those Spaces refuses.
 */
export async function commitSessionArea(
  target: ChangesTarget,
): Promise<GitCommitRefusal | null> {
  const initial = useGitStore.getState();
  const current = captureChangesStatus(target, initial);
  const parts = sessionAreaParts(sessionArea(target, initial.statuses));
  for (const part of parts) {
    const refusal = explicitCommitRefusal(part.spacePath, {
      kind: "space",
      path: "",
      label: "space",
    });
    if (refusal) return refusal;
  }
  for (const part of parts) {
    // A previous Space's commit may have outlived the connection.
    if (!current(useGitStore.getState())) return null;
    await commitPathsAndMaybeSync(
      part.spacePath,
      part.paths,
      target.projectPath ?? undefined,
    );
  }
  return null;
}
