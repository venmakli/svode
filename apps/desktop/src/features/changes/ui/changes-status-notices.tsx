import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { refreshGitStatus } from "@/features/git";
import * as m from "@/paraglide/messages.js";
import type { ChangesStatus } from "../hooks/use-session-area";
import { changesCount } from "./changes-toolbar";

/** Report every Space, including those with no rows in the current filter. */
export function ChangesStatusNotices({
  view,
  nameOf,
}: {
  view: ChangesStatus;
  nameOf?: (path: string) => string;
}) {
  return view.snapshots.map(({ spacePath, status, error, confirmed }) => {
    const name = nameOf?.(spacePath);
    const prefix = name ? `${name} · ` : "";
    if (error)
      return (
        <Alert
          key={spacePath}
          className="mx-4 mb-2 w-auto [overflow-wrap:anywhere]"
        >
          <AlertDescription>
            {prefix}
            {error.kind === "timed_out"
              ? m.changes_repository_timeout({ repository: error.repository })
              : m.changes_repository_failed()}
          </AlertDescription>
          {status && <p>{m.git_status_last_known()}</p>}
          <Button
            variant="outline"
            size="sm"
            className="mt-1 justify-self-start"
            aria-label={name ? `${m.changes_retry()} · ${name}` : undefined}
            onClick={() => void refreshGitStatus(spacePath)}
          >
            {m.changes_retry()}
          </Button>
        </Alert>
      );
    if (!confirmed)
      return (
        <div
          key={spacePath}
          role="status"
          className="mx-4 mb-2 text-sm text-muted-foreground [overflow-wrap:anywhere]"
        >
          {prefix}
          {m.changes_updating()} {status && m.git_status_last_known()}
          {!status && <Skeleton className="mt-2 h-8" />}
        </div>
      );
    if (status.omittedFiles > 0)
      return (
        <Alert
          key={spacePath}
          className="mx-4 mb-2 w-auto [overflow-wrap:anywhere]"
          data-changes-list-truncated
        >
          <AlertDescription>
            {prefix}
            {m.changes_list_truncated({
              shown: changesCount(status.files.length, false),
              total: changesCount(status.totalFiles, false),
            })}
          </AlertDescription>
        </Alert>
      );
    return null;
  });
}
