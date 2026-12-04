import { isImageSourcePath } from "@/platform/media/media-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { lazy, Suspense } from "react";
import { AlertTriangle, FileText } from "lucide-react";

import {
  Alert,
  AlertAction,
  AlertDescription,
  AlertTitle,
} from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import type { CollectionItemPeekScreen } from "@/features/collection/app-shell";
import * as m from "@/paraglide/messages.js";
import {
  MarkdownReader,
  type MarkdownReaderPolicy,
} from "@/shared/ui/markdown-reader";

import {
  agentContextArtifactExternalOpenTarget,
  agentContextSkillFileSource,
} from "../api/agent-context-api";
import { useSkillMarkdownFile } from "../hooks/use-skill-files";
import type { AgentContextItem, AgentContextSkillFile } from "../model/types";
import { AgentContextArtifactOpenWith } from "./artifact-open-with";
import { AgentContextContentTruncatedNotice } from "./content-truncated-notice";

const DocumentSurface = lazy(async () => ({
  default: (await import("@/features/document/app-shell")).DocumentSurface,
}));
const MediaSurface = lazy(async () => ({
  default: (await import("@/features/media/app-shell")).MediaSurface,
}));

const fileReaderPolicy: MarkdownReaderPolicy = {};

/**
 * The screen of a file of a skill, only to view it, wherever it lies:
 * Markdown in the reader, documents and media in their own viewers. "Open
 * with" opens the file inside the skill owner's root.
 */
export function createSkillFileScreen({
  file,
  item,
  projectPath,
  spacePath,
  spaceId,
  onClose,
}: {
  file: AgentContextSkillFile;
  projectPath: string;
  spacePath: string;
  spaceId: string | null;
  item: AgentContextItem;
  onClose(): void;
}): CollectionItemPeekScreen {
  const openTarget = {
    canonicalArtifactPath: file.canonicalPath,
    ownerRoot: item.ownerPath,
  };
  const remote = isRemoteCopyKey(item.id);
  if (file.kind === "markdown") {
    return {
      content: <SkillMarkdownFile itemId={item.id} path={file.path} />,
      identity: { icon: <FileText />, name: file.name },
      openWith: remote ? undefined : (
        <AgentContextArtifactOpenWith {...openTarget} />
      ),
    };
  }
  if (
    remote &&
    ((file.kind === "media" && !isImageSourcePath(file.path)) ||
      /\.html?$/i.test(file.path))
  )
    return {
      content: (
        <Alert>
          <AlertDescription>
            {m.runtime_error_remote_surface_unavailable()}
          </AlertDescription>
        </Alert>
      ),
      identity: { icon: <FileText />, name: file.name },
    };
  const externalOpen = remote
    ? {
        preferenceKey: file.path,
        listApps: async () => [],
        open: async () => {
          throw new Error("Remote file is not a local source");
        },
      }
    : agentContextArtifactExternalOpenTarget(openTarget);
  const source = agentContextSkillFileSource(
    projectPath,
    spaceId,
    item.id,
    file.path,
  );
  return {
    content: (
      <Suspense fallback={<Skeleton className="m-6 h-48" />}>
        {file.kind === "document" ? (
          <DocumentSurface
            file={{
              externalOpen,
              inspect: source.inspectDocument,
              path: remote ? `${item.id}/${file.path}` : file.canonicalPath,
              sourceScope: { projectPath, spacePath },
              read: source.readDocument,
            }}
            onClose={onClose}
          />
        ) : (
          <MediaSurface
            file={{
              createSource: source.createMediaSource,
              externalOpen,
              path: remote ? `${item.id}/${file.path}` : file.canonicalPath,
              sourceScope: { projectPath, spacePath },
            }}
            onClose={onClose}
          />
        )}
      </Suspense>
    ),
    identity: { icon: <FileText />, name: file.name },
    layout: "surface",
  };
}

function SkillMarkdownFile({ itemId, path }: { itemId: string; path: string }) {
  const { retry, state } = useSkillMarkdownFile(itemId, path);
  if (state.phase === "loading") {
    return (
      <div
        className="flex flex-col gap-3"
        data-agent-context-skill-file="loading"
      >
        <Skeleton className="h-6 w-2/3" />
        <Skeleton className="h-32 w-full" />
      </div>
    );
  }
  if (state.phase === "error") {
    return (
      <Alert variant="destructive" data-agent-context-skill-file="error">
        <AlertTriangle />
        <AlertTitle>{m.agent_context_skill_file_error_title()}</AlertTitle>
        <AlertDescription>{state.message}</AlertDescription>
        <AlertAction>
          <Button size="sm" variant="outline" onClick={retry}>
            {m.attachments_retry()}
          </Button>
        </AlertAction>
      </Alert>
    );
  }
  return (
    <div
      className="flex min-w-0 flex-col gap-4"
      data-agent-context-skill-file="ready"
    >
      <AgentContextContentTruncatedNotice truncated={state.truncated} />
      <MarkdownReader content={state.markdown} policy={fileReaderPolicy} />
    </div>
  );
}
