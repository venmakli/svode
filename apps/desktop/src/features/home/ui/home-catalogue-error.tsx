import { TriangleAlert } from "lucide-react";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { useSpace } from "@/features/space";
import * as m from "@/paraglide/messages.js";
import { isRemoteProjectKey } from "../model/home-projects";

/** Keep partial refusals beside the rows and leave active chats in place. */
export function useMainCatalogueError() {
  const active = useSpace((state) => state.activeRootId);
  const projects = useSpace((state) => state.rootSpaces);
  const error = useSpace((state) => state.rootListError);
  return (
    !active &&
    (error !== null ||
      projects.some((project) => project.projectRestriction)) &&
    !projects.some(
      (project) =>
        project.status === "ready" && !isRemoteProjectKey(project.id),
    )
  );
}

/** Recovery of the own-machine Home list; ordinary invalidations remain reads. */
export function HomeCatalogueError({ sidebar = false }: { sidebar?: boolean }) {
  const error = useSpace((state) => state.rootListError);
  const retry = useSpace((state) => state.retryRootSpaces);
  const phase = useSpace((state) => state.rootListRetry);
  const projects = useSpace((state) => state.rootSpaces);
  const main = useMainCatalogueError();
  if (sidebar && main) return null;
  const local = projects.filter((project) => !isRemoteProjectKey(project.id));
  const pending = phase === "checking";
  const available = local.some((project) => project.status === "ready");
  const missing = local.filter(
    (project) => project.projectRestriction === "missingFolder",
  );
  const restricted = local.some((project) => project.projectRestriction);
  const failed = error !== null || restricted;
  if (!failed && !phase) return null;

  const outcome = pending
    ? m.home_recheck_pending()
    : error !== null
      ? m.home_recheck_failed()
      : restricted
        ? available
          ? m.home_recheck_partial()
          : m.home_recheck_locked()
        : local.length
          ? m.home_recheck_success()
          : m.home_recheck_empty();

  async function recheck(button: HTMLButtonElement) {
    if (pending) return;
    const doc = button.ownerDocument;
    await retry();
    // A changed result can move recovery between the main area and sidebar.
    if (!button.isConnected && doc.activeElement === doc.body) {
      doc
        .querySelector<HTMLElement>(
          "[data-home-retry], [data-home-recheck-result]",
        )
        ?.focus();
    }
  }

  const alert =
    failed || pending ? (
      <Alert
        aria-atomic="true"
        className={sidebar ? "wrap-anywhere" : "max-w-lg mb-4 wrap-anywhere"}
      >
        <TriangleAlert />
        <AlertTitle>
          {phase
            ? outcome
            : error
              ? m.home_project_list_failed()
              : available
                ? m.home_projects_partial()
                : m.home_projects_locked()}
        </AlertTitle>
        <AlertDescription className="flex min-w-0 flex-col items-start gap-2">
          {error !== null ? (
            <span>{error}</span>
          ) : (
            <>
              {missing.map((project) => (
                <span key={project.id}>
                  {m.home_recheck_folder({ name: project.name })}
                </span>
              ))}
              {local.some(
                (project) => project.projectRestriction === "unverified",
              ) || !missing.length ? (
                <span>{m.home_projects_recheck()}</span>
              ) : null}
            </>
          )}
          <Button
            data-home-retry=""
            size="sm"
            variant="outline"
            aria-disabled={pending || undefined}
            aria-busy={pending || undefined}
            onClick={(event) => void recheck(event.currentTarget)}
          >
            {m.changes_retry()}
          </Button>
        </AlertDescription>
      </Alert>
    ) : (
      <p
        role="status"
        data-home-recheck-result=""
        tabIndex={-1}
        className="text-sm text-muted-foreground"
      >
        {outcome}
      </p>
    );
  return sidebar ? <div className="px-2">{alert}</div> : alert;
}
