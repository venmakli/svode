import { TriangleAlert } from "lucide-react";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { useSpace } from "@/features/space";
import * as m from "@/paraglide/messages.js";

/** Recovery of the own-machine Home list; ordinary invalidations remain reads. */
export function HomeCatalogueError({ sidebar = false }: { sidebar?: boolean }) {
  const error = useSpace((state) => state.rootListError);
  const retry = useSpace((state) => state.retryRootSpaces);
  const loading = useSpace((state) => state.isLoadingRoots);
  if (!error) return null;
  const alert = (
    <Alert className={sidebar ? undefined : "max-w-lg mb-4"}>
      <TriangleAlert />
      <AlertTitle>{m.home_project_list_failed()}</AlertTitle>
      <AlertDescription className="flex flex-col items-start gap-2">
        <span>{error}</span>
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
