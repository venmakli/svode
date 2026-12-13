import { TriangleAlert } from "lucide-react";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { useSpace } from "@/features/space";
import * as m from "@/paraglide/messages.js";
import { isRemoteProjectKey } from "../model/home-projects";

/** Recovery of the own-machine Home list; ordinary invalidations remain reads. */
export function HomeCatalogueError({ sidebar = false }: { sidebar?: boolean }) {
  const error = useSpace((state) => state.rootListError);
  const retry = useSpace((state) => state.retryRootSpaces);
  const loading = useSpace((state) => state.isLoadingRoots);
  const projects = useSpace((state) => state.rootSpaces);
  if (!error && !projects.some((project) => project.projectRestriction))
    return null;
  const available = projects.some(
    (project) => project.status === "ready" && !isRemoteProjectKey(project.id),
  );
  const missing = projects.some(
    (project) => project.projectRestriction === "missingFolder",
  );
  const alert = (
    <Alert className={sidebar ? undefined : "max-w-lg mb-4"}>
      <TriangleAlert />
      <AlertTitle>
        {error
          ? m.home_project_list_failed()
          : available
            ? m.home_projects_partial()
            : m.home_projects_locked()}
      </AlertTitle>
      <AlertDescription className="flex flex-col items-start gap-2">
        <span>
          {error ||
            (missing ? m.home_projects_reconnect() : m.home_projects_recheck())}
        </span>
        <Button
          size="sm"
          variant="outline"
          disabled={loading}
          aria-busy={loading || undefined}
          onClick={() => void retry()}
        >
          {m.changes_retry()}
        </Button>
      </AlertDescription>
    </Alert>
  );
  return sidebar ? <li className="px-2">{alert}</li> : alert;
}
