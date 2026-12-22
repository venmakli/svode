import { useEffect } from "react";
import { Outlet } from "@tanstack/react-router";
import * as m from "@/paraglide/messages.js";
import { Button } from "@/components/ui/button";
import { StartupTarget } from "../startup";
import { IdentityDialog } from "@/features/identity";
import { useIdentityCheck } from "@/features/identity";
import { useIdentityGateState } from "@/features/identity";
import { PageFilenameWarningDialog } from "@/features/page";
import { SettingsDialogs } from "./settings-dialogs";

/**
 * Mounted under the Git check. A Git that went missing or too old since then
 * is handed back to that check instead of showing as an unreadable identity.
 */
export function IdentityGate({
  onGitUnavailable,
}: {
  onGitUnavailable: () => Promise<void>;
}) {
  useIdentityCheck();
  const { loaded, loading, loadError, source, retryLoad } =
    useIdentityGateState();
  const gitUnavailable = loadError?.kind === "git_unavailable";

  // Every new refusal (`loadError` changes per failed read) checks Git again.
  useEffect(() => {
    if (gitUnavailable) void onGitUnavailable();
  }, [gitUnavailable, loadError, onGitUnavailable]);

  if (loadError && !gitUnavailable) {
    return (
      <>
        <StartupTarget action />
        <IdentityLoadError
          loading={loading}
          onRetry={() => {
            void retryLoad().catch((err) => {
              console.error("load global identity failed:", err);
            });
          }}
        />
      </>
    );
  }

  if (!loaded || gitUnavailable) {
    return null;
  }

  if (source === "missing") {
    return (
      <>
        <StartupTarget action />
        <IdentityDialog open={true} />
      </>
    );
  }

  return (
    <>
      <Outlet />
      <SettingsDialogs />
      <PageFilenameWarningDialog />
    </>
  );
}

function IdentityLoadError({
  loading,
  onRetry,
}: {
  loading: boolean;
  onRetry: () => void;
}) {
  return (
    <div className="flex h-screen w-screen items-center justify-center bg-background px-6">
      <div className="flex max-w-sm flex-col gap-3 text-center">
        <h1 className="text-lg font-semibold">
          {m.identity_load_error_title()}
        </h1>
        <p className="text-sm text-muted-foreground">
          {m.identity_load_error_description()}
        </p>
        <div className="pt-1">
          <Button onClick={onRetry} disabled={loading}>
            {m.identity_load_retry()}
          </Button>
        </div>
      </div>
    </div>
  );
}
