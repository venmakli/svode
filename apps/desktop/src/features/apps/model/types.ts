export interface AppOwner {
  projectPath: string;
  spaceId: string | null;
  spacePath: string;
  ownerPath: string;
}

export type AppRuntimeType = "static" | "process" | "url";
export type AppProcessPhase = "setup" | "starting" | "waiting_for_url";
export type AppProcessControlAction =
  | "retry"
  | "restart"
  | "stop"
  | "rerun_setup";

export interface AppProcessLogs {
  stdout: string;
  stderr: string;
}

export interface AppProcessDetails {
  managed: boolean;
  hasSetup: boolean;
  logs: AppProcessLogs;
}

export interface AppManifestDiagnostic {
  code: string;
  path: string;
  message: string;
}

export interface MissingAppVariable {
  referenceName: string;
  entryName: string;
}

export type AppVariablesProblemCategory =
  | "unavailable"
  | "legacy_format"
  | "invalid_config"
  | "blocked_journal"
  | "pending_save"
  | "unknown";

export interface AppVariablesProblem {
  category: AppVariablesProblemCategory;
  owner: { scope: "global" } | { scope: "project" } | { scope: "space" };
  file: string | null;
}

export type AppManifestInspection = Exclude<
  AppSession,
  { status: "loading" | "error" }
>;

export type AppSession =
  | { status: "loading" }
  | { status: "error"; reason?: string }
  | { status: "missing"; ownerDirectory: string }
  | {
      status: "metadata";
      ownerDirectory: string;
      runtimeType: AppRuntimeType;
      refreshError?: string;
    }
  | {
      status: "invalid";
      ownerDirectory: string;
      diagnostics: AppManifestDiagnostic[];
    }
  | {
      status: "unavailable";
      ownerDirectory: string;
      runtimeType: Exclude<AppRuntimeType, "process">;
      reason: string;
      browserUrl?: string;
      process?: never;
    }
  | {
      status: "unavailable";
      ownerDirectory: string;
      runtimeType: "process";
      reason: string;
      browserUrl?: string;
      process: AppProcessDetails;
      missingVariables?: MissingAppVariable[];
      variablesProblem?: AppVariablesProblem;
    }
  | {
      status: "launching";
      ownerDirectory: string;
      runtimeType: "process";
      phase: AppProcessPhase;
      browserUrl: string;
      process: AppProcessDetails;
    }
  | {
      status: "ready";
      ownerDirectory: string;
      runtimeType: Exclude<AppRuntimeType, "process">;
      viewportUrl: string;
      capabilityToken?: string;
      process?: never;
    }
  | {
      status: "ready";
      ownerDirectory: string;
      runtimeType: "process";
      viewportUrl: string;
      capabilityToken?: never;
      process: AppProcessDetails;
    };
