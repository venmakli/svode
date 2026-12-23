import { Toaster } from "@/components/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { useDictatedDrafts } from "@/features/agent-sessions";
import { GitGate } from "@/features/git/app-shell";
import { RootProjectMenuBridge } from "@/features/home";
import { RootSpacesFollower } from "@/features/space";
import {
  AppPreferencesProvider,
  useAppLocale,
  useAppVersion,
} from "@/features/settings";
import { DogfoodUpdatesProvider } from "@/features/updates";
import { getBuildCommit } from "@/platform/build-info";
import { useWindowCloseGuard } from "./window-close-guard";
import { useWindowQuitGuard } from "./window-quit-guard";
import { StartupTarget } from "../startup";
import { LocalRuntimeStartup } from "@/features/runtime-connection";
import { IdentityGate } from "./identity-gate";

/**
 * The one tooltip provider of the window sits above the routed screen, the
 * settings window and the other app-level dialogs.
 */
export function AppProviders() {
  useWindowCloseGuard();
  useWindowQuitGuard();
  return (
    <TooltipProvider delayDuration={300}>
      <AppPreferencesProvider fallback={null}>
        <LocalizedAppProviders />
      </AppPreferencesProvider>
    </TooltipProvider>
  );
}

function LocalizedAppProviders() {
  useAppLocale();
  useDictatedDrafts();
  const version = useAppVersion();
  const buildCommit = getBuildCommit();

  return (
    <DogfoodUpdatesProvider version={version} buildCommit={buildCommit}>
      <RootProjectMenuBridge />
      <RootSpacesFollower />
      <GitGate
        blocked={<StartupTarget action />}
        renderConnectionFailure={(error, checking, retry) => (
          <LocalRuntimeStartup
            key={error.state}
            failure={error}
            checking={checking}
            retry={retry}
          />
        )}
      >
        {(recheckGit) => <IdentityGate onGitUnavailable={recheckGit} />}
      </GitGate>
      <Toaster />
    </DogfoodUpdatesProvider>
  );
}
