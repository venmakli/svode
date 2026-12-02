import { useEffect, useState } from "react";
import { searchMentionTargets, type MentionTarget } from "../api/attachments";

const MENTION_DEBOUNCE_MS = 150;

/** Pages and files of the project an `@` search for `query` offers. */
export function useMentionTargets(
  projectPath: string | null,
  query: string,
): { targets: MentionTarget[]; error: string | null } {
  const [result, setResult] = useState<{
    projectPath: string;
    query: string;
    targets: MentionTarget[];
    error: string | null;
  } | null>(null);
  useEffect(() => {
    if (!projectPath) return;
    let cancelled = false;
    const timer = window.setTimeout(() => {
      void searchMentionTargets(projectPath, query)
        .then((found) => {
          if (!cancelled)
            setResult({ projectPath, query, targets: found, error: null });
        })
        .catch((error: unknown) => {
          if (!cancelled)
            setResult({
              projectPath,
              query,
              targets: [],
              error: error instanceof Error ? error.message : String(error),
            });
        });
    }, MENTION_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [projectPath, query]);
  return result?.projectPath === projectPath && result.query === query
    ? result
    : { targets: [], error: null };
}
