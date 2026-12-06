import { isRemoteCopyKey } from "@/platform/runtime/copy-address";
import { useAppSession } from "../hooks/use-app-session";
import { useAppSourceReload } from "../hooks/use-app-source-reload";
import type { AppOwner, AppSession } from "../model/types";
import {
  AppLoadingState,
  AppProcessState,
  AppRecovery,
  processFailureCopy,
  processPhaseCopy,
  variablesProblemDescription,
} from "./app-state-ui";
import { ReadyAppViewport } from "./ready-app-viewport";
import * as m from "@/paraglide/messages.js";

export function AppSurface({
  owner,
  variablesOpen,
  onOpenVariables,
}: {
  owner: AppOwner;
  variablesOpen?: boolean;
  onOpenVariables(): void;
}) {
  const { rerunSetup, restart, retry, session, stop, showFiles, openBrowser, prepared } = useAppSession(
    owner,
    variablesOpen,
  );
  const sourceRevision = useAppSourceReload(session, retry);

  return (
    <AppViewport
      session={session}
      sourceRevision={sourceRevision}
      revalidateOnReload={prepared}
      onRetry={retry}
      onRestart={restart}
      onStop={stop}
      onRerunSetup={rerunSetup}
      onShowFiles={
        isRemoteCopyKey(owner.projectPath)
          ? undefined
          : showFiles
      }
      onOpenBrowser={openBrowser}
      onVariables={onOpenVariables}
    />
  );
}

export function AppViewport({
  session,
  sourceRevision = 0,
  revalidateOnReload = false,
  onRetry,
  onRestart,
  onStop,
  onRerunSetup,
  onShowFiles,
  onOpenBrowser,
  onVariables,
}: {
  session: AppSession;
  sourceRevision?: number;
  revalidateOnReload?: boolean;
  onRetry(): void;
  onRestart(): void;
  onStop(): void;
  onRerunSetup(): void;
  onShowFiles?: () => void;
  onOpenBrowser(url: string): void;
  onVariables?(): void;
}) {
  if (session.status === "loading") return <AppLoadingState />;
  if (session.status === "error") {
    return (
      <AppRecovery
        title={m.app_load_error_title()}
        description={session.reason ?? m.app_load_error_description()}
        onRetry={onRetry}
        onShowFiles={onShowFiles}
      />
    );
  }
  if (session.status === "metadata") {
    return (
      <AppRecovery
        title={m.app_unavailable_title()}
        description={[
          m.app_remote_manifest_only({
            runtime: session.runtimeType,
          }),
          session.refreshError,
        ]
          .filter(Boolean)
          .join(" ")}
        onRetry={onRetry}
      />
    );
  }
  if (session.status === "missing") {
    return (
      <AppRecovery
        title={m.app_missing_title()}
        description={m.app_missing_description()}
        onRetry={onRetry}
        onShowFiles={onShowFiles}
      />
    );
  }
  if (session.status === "invalid") {
    const diagnostic = session.diagnostics[0];
    return (
      <AppRecovery
        title={m.app_invalid_title()}
        description={
          diagnostic
            ? `${diagnostic.path}: ${diagnostic.message}`
            : m.app_invalid_description()
        }
        onRetry={onRetry}
        onShowFiles={onShowFiles}
      />
    );
  }
  if (session.status === "launching") {
    const copy = processPhaseCopy(session.phase);
    return (
      <AppProcessState
        title={copy.title}
        description={copy.description}
        logs={session.process.logs}
        onStop={onStop}
      />
    );
  }
  if (session.status === "unavailable") {
    const browserUrl = session.browserUrl;
    const processCopy =
      session.runtimeType === "process"
        ? processFailureCopy(session.reason)
        : undefined;
    const needsVariables = session.reason === "missing_app_variables";
    const variablesProblem =
      session.runtimeType === "process" &&
      session.reason === "unreadable_app_variables"
        ? session.variablesProblem
        : undefined;
    const unreadableVariables = session.reason === "unreadable_app_variables";
    const canRetry = !needsVariables && !unreadableVariables;
    const missingNames =
      session.runtimeType === "process"
        ? (session.missingVariables?.map((item) => item.referenceName) ?? [])
        : [];
    return (
      <AppRecovery
        title={processCopy?.title ?? m.app_unavailable_title()}
        description={
          needsVariables && missingNames.length > 0
            ? m.app_variables_missing_description({
                names: missingNames.join(", "),
              })
            : variablesProblem
              ? variablesProblemDescription(variablesProblem)
              : (processCopy?.description ?? m.app_unavailable_description())
        }
        logs={session.process?.logs}
        onRetry={canRetry ? onRetry : undefined}
        onRerunSetup={
          canRetry && session.process?.hasSetup ? onRerunSetup : undefined
        }
        onShowFiles={onShowFiles}
        onOpenBrowser={browserUrl ? () => onOpenBrowser(browserUrl) : undefined}
        onVariables={
          onVariables && (needsVariables || session.runtimeType === "process")
            ? onVariables
            : undefined
        }
        onCheckAgain={unreadableVariables ? onRetry : undefined}
      />
    );
  }

  return (
    <ReadyAppViewport
      key={session.viewportUrl}
      session={session}
      sourceRevision={sourceRevision}
      onReloadStatic={onRetry}
      onReloadNonStatic={revalidateOnReload ? onRetry : undefined}
      onRestart={onRestart}
      onStop={onStop}
      onRerunSetup={onRerunSetup}
      onShowFiles={onShowFiles}
      onOpenBrowser={onOpenBrowser}
      onVariables={onVariables ?? (() => undefined)}
    />
  );
}
