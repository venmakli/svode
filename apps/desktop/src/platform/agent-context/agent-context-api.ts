import {
  issueContentSource,
  readContentSource,
  type ContentSourceHandle,
} from "@/platform/content-source/content-source-api";
import { isImageSourcePath } from "@/platform/media/media-api";
import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import type { DocumentSourceDescriptorDto } from "@/platform/document/document-api";
import type { MediaSourceSessionDto } from "@/platform/media/media-api";
import { invokeCommand } from "@/platform/native/invoke";
import { invokeRuntime } from "@/platform/runtime/client";
import {
  listenScopedSignal,
  type AgentContextInvalidationSignal,
} from "@/platform/runtime/signals";

/** The id of a built-in agent of the registry. */
export type AgentIdDto = string;
export type AgentContextSourceHealthDto = "degraded" | "normal";
export type AgentContextLinkKindDto =
  | "direct"
  | "symbolic_link"
  | "directory_alias";

export interface AgentContextReferenceDto {
  path: string;
  canonicalPath: string | null;
  depth: number;
  status:
    | "cyclic"
    | "included"
    | "outside_boundary"
    | "requires_client_approval"
    | "unreadable";
  preview: AgentContextMarkdownPreviewDto | null;
}

export interface AgentContextMarkdownPreviewDto {
  markdown: string;
  truncated: boolean;
  bytesRead: number;
  totalBytes: number;
}

export interface AgentContextDiagnosticDto {
  code: string;
  severity: "warning" | "error";
  message: string;
  path: string | null;
  adapterId: AgentIdDto | null;
}

export type AgentContextSkillMetadataLeafDto =
  | { kind: "text"; value: string }
  | { kind: "list"; value: string[] };

export type AgentContextSkillMetadataValueDto =
  | AgentContextSkillMetadataLeafDto
  | { kind: "object"; value: Record<string, AgentContextSkillMetadataLeafDto> };

export interface AgentContextLocationDto {
  /** `target`: from the target root, `""` being the root itself; `home`: from `~`. */
  kind: "target" | "home" | "absolute";
  path: string;
}

export type AgentContextSkillFieldDto = "frontmatter" | "name" | "description";

/** An agent that finds a skill and does not load it. */
export interface AgentContextSkillRejectionDto {
  agent: AgentIdDto;
  /** Only `frontmatter` when the file has none. */
  missing: AgentContextSkillFieldDto[];
}

export interface AgentContextItemSourceDto {
  path: string;
  target: string | null;
  linkKind: AgentContextLinkKindDto;
  readers: {
    agent: AgentIdDto;
    supersededBy: string | null;
    /** The agent has the plugin installed but off. */
    disabled: boolean;
    /** The agent keeps whether the plugin is on outside the device's files. */
    unverified: boolean;
    /** What the agent requires of a skill file and this one lacks. */
    missing: AgentContextSkillFieldDto[];
  }[];
}

export type AgentContextUnappliedDto =
  | { kind: "not_found" }
  | { kind: "superseded"; by: string[] }
  | { kind: "disabled" }
  | { kind: "rejected"; by: AgentContextSkillRejectionDto[] };

export type AgentContextPluginComponentKindDto =
  | "commands"
  | "subagents"
  | "hooks"
  | "rules"
  | "executables"
  | "lsp_servers"
  | "themes";

export interface AgentContextPluginDto {
  directory: string;
  composition: "declared" | "code";
  manifest: {
    /** The manifest's file name, such as `plugin.json`. */
    file: string;
    version: string | null;
    author: string | null;
    homepage: string | null;
    repository: string | null;
    license: string | null;
    keywords: string[];
  } | null;
  counts: { kind: AgentContextPluginComponentKindDto; count: number }[];
  /** The item's preview is the plugin's `README.md`. */
  hasReadme: boolean;
}

/** How a client starts an MCP server, as declared, with secrets dropped. */
export interface AgentContextMcpDto {
  /** The command and its arguments, secret ones hidden; empty for a remote server. */
  command: string[];
  /** The URL without userinfo, query and fragment. */
  url: string | null;
  /** Declared in the local scope of Claude Code. */
  projectOnly: boolean;
}

export interface AgentContextItemDto {
  id: string;
  kind: "instruction" | "skill" | "plugin" | "mcp_server";
  name: string;
  description: string | null;
  path: string;
  ownerRoot: string;
  location: AgentContextLocationDto;
  modifiedAt: string | null;
  health: AgentContextSourceHealthDto;
  healthReasons: string[];
  providers: AgentIdDto[];
  unapplied: AgentContextUnappliedDto | null;
  idleReaders: AgentIdDto[];
  /** The agents, enabled or off in Svode, that find the skill and do not load it. */
  rejections: AgentContextSkillRejectionDto[];
  sources: AgentContextItemSourceDto[];
  preview: AgentContextMarkdownPreviewDto;
  references: AgentContextReferenceDto[];
  skill: {
    /** The canonical skill folder. */
    directory: string;
    /** Whether the folder holds files Svode supports besides `SKILL.md`. */
    hasFiles: boolean;
    license: string | null;
    compatibility: string | null;
    metadata: Record<string, AgentContextSkillMetadataValueDto> | null;
    allowedTools: string | null;
  } | null;
  plugin: AgentContextPluginDto | null;
  mcp: AgentContextMcpDto | null;
  /** A plugin's skills, instructions and MCP servers, with its providers and sources. */
  components: AgentContextItemDto[];
  /** The image the source declares, as a data URI. */
  icon: string | null;
  /** A part of the Svode integration. */
  managedBySvode: boolean;
}

export interface AgentContextSnapshotDto {
  machineId?: string;
  participantId?: string;
  runtimeInstanceId?: string;
  generation: number;
  projectRoot: string;
  targetRoot: string;
  repositoryRoot: string;
  enabledAgents: AgentIdDto[];
  items: AgentContextItemDto[];
  diagnostics: AgentContextDiagnosticDto[];
  observedProjectPaths: string[];
  observedPersonalPaths: string[];
}

/** A supported file of a skill folder, or a folder holding one. */
export interface AgentContextSkillFileDto {
  /** The path inside the skill folder, `/`-separated. */
  path: string;
  canonicalPath: string;
  name: string;
  kind: "directory" | "markdown" | "document" | "media";
  /** The lowercased extension; empty for a folder. */
  format: string;
  availability: "available" | "limited" | "external_only";
  modifiedAt: string | null;
  sizeBytes: number | null;
}

export interface AgentContextSkillFilesDto {
  path: string;
  files: AgentContextSkillFileDto[];
}

interface AgentContextTargetInput extends Record<string, unknown> {
  projectPath: string;
  spacePath: string;
}

export function getAgentContext(projectPath: string, spacePath: string) {
  return invokeRuntime<AgentContextSnapshotDto>("agent_context_get_items", {
    projectPath,
    spacePath,
  } satisfies AgentContextTargetInput);
}

export function refreshAgentContext(projectPath: string, spacePath: string) {
  return invokeRuntime<AgentContextSnapshotDto>("agent_context_refresh_items", {
    projectPath,
    spacePath,
  } satisfies AgentContextTargetInput);
}

/** The files directly inside `path` of a skill folder; `""` is the folder. */
export function listAgentContextSkillFiles(itemId: string, path: string) {
  return invokeRuntime<AgentContextSkillFilesDto>(
    "agent_context_list_skill_files",
    { itemId, path },
  );
}

/** The text of a Markdown file of a skill. */
export function readAgentContextSkillFile(itemId: string, path: string) {
  return invokeRuntime<AgentContextMarkdownPreviewDto>(
    "agent_context_read_skill_file",
    { itemId, path },
  );
}

/** A document of a skill folder, through its issued catalogue item and project. */
export function inspectAgentContextSkillDocument(
  projectPath: string,
  spaceId: string | null,
  itemId: string,
  path: string,
) {
  return issueContentSource<DocumentSourceDescriptorDto>(
    { projectPath, spaceId, targetPath: path },
    "skill_document",
    { itemId },
  );
}
export function readAgentContextSkillDocument(
  source: ContentSourceHandle,
  signal?: AbortSignal,
) {
  return readContentSource(source, signal);
}
export function createAgentContextSkillMediaSource(
  projectPath: string,
  spaceId: string | null,
  itemId: string,
  path: string,
) {
  if (isImageSourcePath(path))
    return issueContentSource<MediaSourceSessionDto>(
      { projectPath, spaceId, targetPath: path },
      "skill_image",
      { itemId },
    );
  if (isRemoteCopyKey(projectPath))
    return Promise.reject({
      kind: "source_unavailable",
      message: "Remote playback unavailable",
    });
  return invokeCommand<MediaSourceSessionDto>(
    "agent_context_create_skill_media_source",
    { itemId, path },
  );
}

export function listenAgentContextChanged(
  projectPath: string,
  spacePath: string,
  handler: (payload: AgentContextInvalidationSignal) => void,
): Promise<() => void> {
  return listenScopedSignal(
    { kind: "space", project: projectPath, space: spacePath },
    (signal) => {
      if (
        signal.name === "runtime:refresh" &&
        signal.payload.projectPath === projectPath
      ) {
        handler({ projectPath, spacePath, paths: [] });
        return;
      }
      if (
        signal.name === "agent-context:changed" &&
        signal.payload.projectPath === projectPath &&
        signal.payload.spacePath === spacePath
      ) {
        handler(signal.payload);
      }
    },
  );
}
