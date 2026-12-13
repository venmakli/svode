import type {
  LfsDownloadStopDto,
  LfsMissingDto,
  LfsSendStopDto,
  LfsUnsentDto,
  MoveContentResultDto,
  ProjectWindowRequestDto,
  SpaceConfigUnreadableDto,
  SpaceInfoDto,
} from "@/platform/space/space-types";

export type SpaceGitType = "inline" | "independent" | "submodule";

export type SpaceStatus = "ready" | "missing" | "broken";

export type LfsState = "n/a" | "ready" | "missing-creds" | "pulling";

/** The files the last LFS download left without content and why it stopped. */
export type LfsMissing = LfsMissingDto;

/** Why the last LFS download stopped with files still missing. */
export type LfsDownloadStop = LfsDownloadStopDto;

/** The LFS files of published commits whose content is still to send, and why. */
export type LfsUnsent = LfsUnsentDto;

/** Why the LFS content of published commits was not sent. */
export type LfsSendStop = LfsSendStopDto;

/**
 * The LFS state of one repository, with `ready` the files left without
 * content, and the files whose content is still to send.
 */
export interface LfsStatus {
  state: LfsState;
  missing: LfsMissing | null;
  unsent: LfsUnsent | null;
}

export type WindowOpenIntent =
  | { kind: "home" }
  | { kind: "project"; projectId: string };

/** How a window entered a project: it serves it now, another window took the action, or it failed. */
export type RootEntry = "opened" | "otherWindow" | "failed";
export type RootEntryResult = RootEntry | { failureMessage: string };

/** What the window of a project does for an action started in another window. */
export type ProjectWindowRequest = ProjectWindowRequestDto;

/** Why the config of a project or space exists but cannot be read. */
export type SpaceConfigUnreadable = SpaceConfigUnreadableDto;

/** Where a moved item landed and the parent Pages the move converted. */
export type MoveContentResult = MoveContentResultDto;

export interface SpaceInfo {
  id: string;
  name: string;
  icon: string;
  description: string;
  path: string;
  relativePath?: string;
  machineName?: string;
  machineAddress?: string;
  hasSpaces: boolean;
  hasSchema: boolean;
  hasApp?: boolean;
  lastOpened: string | null;
  status: SpaceStatus;
  projectRestriction?: SpaceInfoDto["projectRestriction"];
  lfsState: LfsState;
  /** With `lfsState` `ready`, set when not every LFS file is downloaded. */
  lfsMissing?: LfsMissing | null;
  /** Set while LFS content of published commits is still to send. */
  lfsUnsent?: LfsUnsent | null;
  /** Its spaces and settings stay hidden until the config reads again. */
  configUnreadable?: SpaceConfigUnreadable;
}

export interface TreeNode {
  name: string;
  path: string;
  title: string;
  icon: string | null;
  description?: string | null;
  has_changes: boolean;
  has_schema: boolean;
  has_app?: boolean;
  parent?: string | null;
  kind?: "page" | "folder" | "collection" | "app";
  source_shape?: "file" | "directory";
  hasChildren?: boolean;
  has_children?: boolean;
  name_conflict?: {
    parentPath: string | null;
    conflicts: Array<{ path: string; title: string }>;
  };
  children: TreeNode[];
}

export interface SpaceConfig {
  name: string;
  description: string;
  icon: string;
  spaces?: SpaceRef[];
  agent?: AgentConfig;
  defaults?: SpaceDefaults;
  git?: GitSpaceConfig;
  assets?: AssetsSpaceConfig;
}

export interface GitSpaceConfig {
  autoSync?: boolean;
  autoCommitStructural?: boolean;
  autoCommitSystem?: boolean;
}

export type AssetsStrategy = "local" | "in-git" | "lfs-remote" | "lfs-s3";

export interface AssetsS3Config {
  endpoint: string;
  bucket: string;
  region: string;
  prefix: string;
}

export interface BinaryRoutingConfig {
  version: number;
  lfsExtensions: string[];
  lfsThresholdBytes: number | null;
  // The formats the `local` strategy keeps out of Git; absent means the
  // default set.
  localExtensions?: string[];
  [key: string]: unknown;
}

export interface AssetsSpaceConfig {
  strategy: AssetsStrategy;
  binaryRouting?: BinaryRoutingConfig;
  s3?: AssetsS3Config;
}

export interface SpaceRef {
  id: string;
  path: string;
  repo?: string;
}

export interface AgentConfig {
  clis?: string[];
  defaultModel?: string;
  systemPrompt?: string;
  maxTurns?: number;
  maxTimeout?: number;
}

export interface SpaceDefaults {
  agent?: AgentConfig;
}

export interface LocalConfig {
  agent?: unknown;
  expandedPaths: string[];
}
