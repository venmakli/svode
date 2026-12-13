import type { FileSignal } from "@/platform/runtime/signals";
import type { NavigationItemDto } from "@/platform/navigation/navigation-api";
export type SpaceGitTypeDto = "inline" | "independent" | "submodule";

export type SpaceStatusDto = "ready" | "missing" | "broken";

export type LfsStateDto = "n/a" | "ready" | "missing-creds" | "pulling";

/** An LFS file of the current version, relative to its repository. */
export interface LfsFileDto {
  path: string;
  size: number;
}

/** Why the last LFS download stopped with files still missing. */
export type LfsDownloadStopDto =
  | { kind: "no-access" }
  | { kind: "unreachable" }
  | { kind: "stalled" }
  | { kind: "not-on-server" }
  | { kind: "other"; detail: string };

/** The files the last LFS download left without content and why. */
export interface LfsMissingDto {
  files: LfsFileDto[];
  bytes: number;
  stop: LfsDownloadStopDto;
}

/** Why the LFS content of published commits was not sent. */
export type LfsSendStopDto =
  | { kind: "unreachable" }
  | { kind: "no-access" }
  | { kind: "stalled"; path: string | null; size: number | null }
  | { kind: "not-on-device" }
  | { kind: "other"; detail: string };

/**
 * The send queue of a repository: LFS files of published commits whose
 * content the next sync sends, and why the last send failed.
 */
export interface LfsUnsentDto {
  files: LfsFileDto[];
  bytes: number;
  stop: LfsSendStopDto;
}

/**
 * LFS status of a repository: `pulling` while a download runs,
 * `missing-creds` without access; with `ready`, `missing` set means not
 * every file is downloaded. `unsent` is set while the send queue is not
 * empty.
 */
export interface LfsStatusDto {
  state: LfsStateDto;
  missing: LfsMissingDto | null;
  unsent: LfsUnsentDto | null;
}

export interface LfsStatusSnapshotDto extends LfsStatusDto {
  gitLfsAvailable?: boolean;
  gitLfsVersion?: string | null;
}

export interface LfsStateChangedEventDto extends LfsStatusDto {
  projectPath: string;
  spaceId: string | null;
}

export type LfsRemoteDiagnosticReasonDto =
  | "ready"
  | "git-lfs-missing"
  | "remote-missing"
  | "auth-required"
  | "lfs-unavailable"
  | "unreachable"
  | "probe-failed";

export type LfsRemoteAuthMethodDto = "https" | "ssh" | "unknown";

export interface LfsRemoteDiagnosticDto {
  state: LfsStateDto;
  reason: LfsRemoteDiagnosticReasonDto;
  authMethod: LfsRemoteAuthMethodDto;
  remoteUrl: string | null;
  terminalCommand: string | null;
  detail: string | null;
}

export type LfsDeclarationStateDto =
  | "published"
  | "pending"
  | "missing"
  | "foreign";

export interface LfsPolicyDiagnosticDto {
  managedPolicyCurrent: boolean;
  uncoveredPaths: string[];
  truncatedCount: number;
  lfsDeclaration: LfsDeclarationStateDto | null;
}

/** Why an existing `.svode/config.json` cannot be read; never a path or contents. */
export type SpaceConfigUnreadableDto =
  | { kind: "conflict" }
  | { kind: "notJson" }
  | { kind: "field"; field: string }
  | { kind: "access" };

export interface SpaceInfoDto {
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
  status: SpaceStatusDto;
  /** Local owner evidence. Absent for embedded and ordinary project lists. */
  projectRestriction?: "missingFolder" | "unverified" | "topologyLocked";
  lfsState: LfsStateDto;
  /** The config exists but cannot be read; the name is then the folder's. */
  configUnreadable?: SpaceConfigUnreadableDto;
}

export interface GitSpaceConfigDto {
  autoSync?: boolean;
  autoCommitStructural?: boolean;
  autoCommitSystem?: boolean;
}

export type AssetsStrategyDto = "local" | "in-git" | "lfs-remote" | "lfs-s3";

export interface AssetsS3ConfigDto {
  endpoint: string;
  bucket: string;
  region: string;
  prefix: string;
}

export interface BinaryRoutingConfigDto {
  version: number;
  lfsExtensions: string[];
  lfsThresholdBytes: number | null;
  // The formats the `local` strategy keeps out of Git; absent means the
  // default set.
  localExtensions?: string[];
  [key: string]: unknown;
}

export type BinaryRoutingStatusDto = "legacy-preset" | "v1" | "unsupported";

export interface EffectiveBinaryRoutingDto {
  status: BinaryRoutingStatusDto;
  version: number | null;
  lfsExtensions: string[];
  lfsThresholdBytes: number | null;
  // The effective list of the `local` strategy: the configured one or the
  // default set; empty for an unsupported version.
  localExtensions: string[];
}

export interface AssetsSpaceConfigDto {
  strategy: AssetsStrategyDto;
  binaryRouting?: BinaryRoutingConfigDto;
  s3?: AssetsS3ConfigDto;
}

export interface EffectiveAssetsConfigDto extends Omit<
  AssetsSpaceConfigDto,
  "binaryRouting"
> {
  defaultS3Prefix: string;
  inheritedFromProject: boolean;
  ownerSpaceId: string | null;
  binaryRouting: EffectiveBinaryRoutingDto;
  // The strategy was set by a newer Svode version; `strategy` then holds its
  // value as written, outside `AssetsStrategyDto`.
  unknownStrategy: boolean;
}

export interface SpaceRefDto {
  id: string;
  path: string;
  repo?: string;
}

export interface AgentConfigDto {
  clis?: string[];
  defaultModel?: string;
  systemPrompt?: string;
  maxTurns?: number;
  maxTimeout?: number;
}

export interface SpaceDefaultsDto {
  agent?: AgentConfigDto;
}

export interface SpaceConfigDto {
  name: string;
  description: string;
  icon: string;
  spaces?: SpaceRefDto[];
  agent?: AgentConfigDto;
  defaults?: SpaceDefaultsDto;
  git?: GitSpaceConfigDto;
  assets?: AssetsSpaceConfigDto;
}

export type EnterProjectResultDto =
  | {
      kind: "opened";
      config: SpaceConfigDto;
      project: SpaceInfoDto;
      copySession?: number;
      /** Prepared host owns all project source reads, even when degraded. */
      hostOwned?: boolean;
      /** Server snapshot was admitted as a window, not an operational project route. */
      degradedRoute?: boolean;
    }
  | { kind: "otherWindow" };

/** What the window of a project does for an action started in another window. */
export type ProjectWindowRequestDto =
  | { kind: "focus" }
  | { kind: "newChat" }
  | { kind: "open"; item: NavigationItemDto }
  | { kind: "search" };

export type WindowOpenIntentDto =
  | { kind: "home" }
  | { kind: "project"; projectId: string };

export interface TreeNodeDto {
  name: string;
  path: string;
  title: string;
  icon: string | null;
  description?: string | null;
  has_changes: boolean;
  has_schema: boolean;
  parent?: string | null;
  kind?: "page" | "folder" | "collection";
  source_shape?: "file" | "directory";
  hasChildren?: boolean;
  has_children?: boolean;
  name_conflict?: {
    parentPath: string | null;
    conflicts: Array<{ path: string; title: string }>;
  };
  children: TreeNodeDto[];
}

export type SpaceFileEventKindDto = NonNullable<FileSignal["kind"]>;

export type SpaceFileEventDto = FileSignal;

export interface SpaceDirtyEventDto {
  space: string;
  affectsTree?: boolean;
}

/** A Page a move turned into a folder Page or back into a leaf. */
export interface ConvertedParentDto {
  oldPath: string;
  newPath: string;
}

/** Result of `move_content`: where the source landed and the parents the move converted. */
export interface MoveContentResultDto {
  newPath: string;
  convertedParents: ConvertedParentDto[];
}
