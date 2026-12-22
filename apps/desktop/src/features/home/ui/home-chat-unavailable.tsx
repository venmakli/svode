import { MessageSquareOff } from "lucide-react";
import {
  Empty,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from "@/components/ui/empty";
import {
  HomeCatalogueError,
  useMainCatalogueError,
} from "./home-catalogue-error";
import * as m from "@/paraglide/messages.js";
import { useHomeProjects } from "../hooks/use-home-projects";

/**
 * The main area of Home when no project can take a new chat: they are open
 * in other windows or unavailable.
 */
export function HomeChatUnavailable() {
  const { projects, availability } = useHomeProjects();
  const mainError = useMainCatalogueError();
  const inOtherWindows = projects.filter(
    (project) => availability(project) === "otherWindow",
  ).length;
  if (mainError) {
    return (
      <div className="flex h-full flex-col items-center overflow-y-auto p-4">
        <div className="my-auto w-full max-w-lg">
          <HomeCatalogueError />
          {inOtherWindows > 0 && (
            <p className="text-sm text-muted-foreground">
              {m.home_chat_no_project_mixed()}
            </p>
          )}
        </div>
      </div>
    );
  }
  const description =
    inOtherWindows === projects.length
      ? m.home_chat_no_project_other_windows()
      : inOtherWindows === 0
        ? m.home_chat_no_project_unavailable()
        : m.home_chat_no_project_mixed();

  return (
    <Empty className="h-full border-0">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <MessageSquareOff />
        </EmptyMedia>
        <EmptyTitle>{m.home_chat_no_project_title()}</EmptyTitle>
        <EmptyDescription>{description}</EmptyDescription>
      </EmptyHeader>
    </Empty>
  );
}
